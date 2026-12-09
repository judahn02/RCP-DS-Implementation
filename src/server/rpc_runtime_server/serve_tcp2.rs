// The tcp2 front end (tcp2_design.md): each bridge keeps one TCP connection open. The main thread
// only accepts connections; each connection gets a reader thread that turns call frames into jobs,
// and a fixed pool of workers runs them and writes the result frames back. The parts shared with
// the other transports (function slots, run_call, Queue) are in rpc_runtime_server.rs.
//
// One request on the server:
//   reader: call frame (id, pack([name, args...])) -> S1 -> Job on the queue
//   worker: takes the job (ASSIGNED) -> runs it (S2, S3) -> packs the reply
//           -> S4 -> writes the result frame (id, status + pack(results)) -> S5
//
// A connection that fails (closed, reset, a bad frame, a write that times out) is shut down. Its
// jobs still in the queue are skipped; the bridge reconnects and sends its call again.

use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::{Progress, Queue, RpcServer, Runtime, slot, unpack_call};
use crate::stubs::{Param, STATUS_ERROR, STATUS_FAILED};
use crate::trace;
use crate::transport::tcp2;

// A worker gives up writing a result to a bridge that has stopped reading after this long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

// One bridge's connection, shared by its reader and whichever workers have its jobs.
struct Conn {
    addr: SocketAddr,
    // A clone of the reader's stream, for writing results. One writer at a time, so frames
    // from different workers don't interleave.
    writer: Mutex<TcpStream>,
    // False once the connection has failed. Workers skip its jobs.
    alive: AtomicBool,
}

impl Conn {
    // Marks the connection failed and shuts the socket down, which also ends its reader's read.
    fn fail(&self, stream: &TcpStream) {
        self.alive.store(false, Ordering::Relaxed);
        let _ = stream.shutdown(Shutdown::Both); // it may already be closed
    }
}

// A call waiting for a free worker.
struct Job {
    conn: Arc<Conn>,
    id: i32,
    body: Vec<u8>, // pack([name, args...])
    received: u64, // when the whole frame had arrived (S1); only used when tracing
}

// Listens, starts the workers, and accepts connections until the process is stopped.
pub(super) fn serve<S: Clone + Send>(server: &RpcServer<S>) {
    let port = server.runtime.port;
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("error: could not listen on port {port}: {e}");
            std::process::exit(1);
        }
    };
    // As the TCP server: 2 <= workers < core count, and at least 2 on small machines.
    let cores = thread::available_parallelism().map_or(2, |n| n.get());
    let workers = (cores - 1).max(2);
    println!("listening on port {port} (tcp2) with {workers} worker threads");

    // A scope lets the threads borrow the runtime and the queue without copying them.
    // Each worker owns a clone of the state; readers are added as bridges connect.
    let runtime = &server.runtime;
    let queue = Queue::new();
    let queue = &queue;
    thread::scope(|scope| {
        for _ in 0..workers {
            let mut state = server.state.clone();
            scope.spawn(move || runtime.worker(&mut state, queue));
        }
        let mut connections = 0u32;
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("warning: accept failed: {e}");
                    continue;
                }
            };
            connections = connections.wrapping_add(1);
            match open(stream, tcp2::id_base(connections)) {
                Ok((conn, stream)) => {
                    scope.spawn(move || reader(conn, stream, queue));
                }
                Err(e) => eprintln!("warning: new connection: {e}"),
            }
        }
    });
}

// Sets up a new connection and sends its hello. Returns the shared part and the reader's stream.
fn open(stream: TcpStream, base: i32) -> io::Result<(Arc<Conn>, TcpStream)> {
    let addr = stream.peer_addr()?;
    // Send each frame right away instead of waiting to batch it (Nagle's algorithm). The buffer
    // sizes are left alone, so the kernel keeps growing them as needed.
    stream.set_nodelay(true)?;
    let mut writer = stream.try_clone()?;
    writer.set_write_timeout(Some(WRITE_TIMEOUT))?;
    tcp2::send_hello(&mut writer, base)?;
    println!("bridge {addr} connected (request IDs from {base})");
    let conn = Arc::new(Conn {
        addr,
        writer: Mutex::new(writer),
        alive: AtomicBool::new(true),
    });
    Ok((conn, stream))
}

// A connection's reader: turns each call frame into a job, until the connection ends.
// No read timeout: a bridge with nothing to do sends nothing, for as long as it likes.
fn reader(conn: Arc<Conn>, mut stream: TcpStream, queue: &Queue<Job>) {
    loop {
        match tcp2::recv_frame(&mut stream) {
            Ok(Some((id, body))) => {
                let received = if trace::server_on() {
                    trace::now_ns()
                } else {
                    0
                };
                queue.push(Job {
                    conn: Arc::clone(&conn),
                    id,
                    body,
                    received,
                });
            }
            Ok(None) => break,
            Err(e) => {
                // Also how a reader ends after a worker shut its connection down.
                if conn.alive.load(Ordering::Relaxed) {
                    eprintln!("warning: bridge {}: {e}", conn.addr);
                }
                break;
            }
        }
    }
    conn.fail(&stream);
    println!("bridge {} disconnected", conn.addr);
}

impl<S> Runtime<S> {
    // A worker: takes jobs from the queue one at a time, forever.
    fn worker(&self, state: &mut S, queue: &Queue<Job>) -> ! {
        loop {
            let job = queue.pop();
            if trace::server_on() {
                trace::server_event(job.id, trace::ASSIGNED, trace::now_ns());
            }
            // Its bridge is gone and will send the call again on a new connection.
            if !job.conn.alive.load(Ordering::Relaxed) {
                continue;
            }
            let reply = self.run_job(state, &job);

            // S4 as the result frame starts going out (after packing), S5 once it's written.
            if trace::server_on() {
                trace::server_event(job.id, trace::RESULT_START, trace::now_ns());
            }
            let mut writer = job.conn.writer.lock().unwrap();
            if let Err(e) = tcp2::send_frame(&mut *writer, job.id, &reply) {
                // Part of a frame may have gone out, so the connection can't be used again.
                if job.conn.alive.load(Ordering::Relaxed) {
                    eprintln!("warning: result for bridge {}: {e}", job.conn.addr);
                }
                job.conn.fail(&writer);
                continue;
            }
            drop(writer);
            if trace::server_on() {
                trace::server_event(job.id, trace::RESULT_SENT, trace::now_ns());
            }
        }
    }

    // Runs one call and returns the reply body: a status byte, then the results when it's OK.
    fn run_job(&self, state: &mut S, job: &Job) -> Vec<u8> {
        // The call is pack([name, args...]); its ID is in the frame header.
        let (params, unpack_ns) = unpack_call(&job.body);
        let call = params.as_deref().and_then(|params| match params {
            [Param::U8s(name), args @ ..] => Some((std::str::from_utf8(name).ok()?, args)),
            _ => None,
        });
        match call {
            // request_id is built in for the other transports; tcp2 has no use for it.
            Some((name, args)) if name != "request_id" && slot(name).is_some() => {
                match self.run_call(state, job.id, name, args, job.received, unpack_ns) {
                    Progress::Done(results) => Self::ok_reply_traced(job.id, &results),
                    _ => vec![STATUS_FAILED],
                }
            }
            _ => vec![STATUS_ERROR],
        }
    }
}
