// The UDP front end (udp_design.md): a main thread on the server's port hands out request IDs
// and answers heartbeats; a fixed pool of workers, each with its own socket and port, receives
// calls, runs them, and sends the results back. The parts shared with TCP (function slots,
// request table, run_call) are in rpc_runtime_server.rs.
//
// One request on the server:
//   main:   REQUEST_ID (client token, counter) -> new ID, table Queued, job on the queue, reply ID
//   worker: takes the job -> table Assigned(port) -> READY (counter, port) to the client
//           -> receives the call in pieces (udp::recv_message) -> table InProgress -> runs it
//           -> table Sending -> sends the reply in pieces (udp::send_message) -> removes the entry
//   main:   HEARTBEAT -> STATUS from the table, at any point

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::thread;
use std::time::Duration;

use super::{Progress, Queue, RpcServer, Runtime, slot, unpack_call};
use crate::stubs::{
    Param, STATUS_ERROR, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_QUEUED, STATUS_READY,
};
use crate::trace;
use crate::transport::udp::{self, Header, Packet};

// Worker threads, each with its own socket on port + 1 + n.
const WORKERS: u16 = 32;
// How long a worker waits for the first piece of the call after READY before giving up.
const CALL_WAIT: Duration = Duration::from_secs(1);

// A request waiting for a worker: who asked, and where to send READY.
struct Job {
    id: i32,
    client: u32,
    counter: u32,
    from: SocketAddr,
}

// Binds the main socket and the workers' sockets, then runs until the process is stopped.
pub(super) fn serve<S: Clone + Send>(server: &RpcServer<S>) {
    let port = server.runtime.port;
    let bind = |port: u16| match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => socket,
        Err(e) => {
            eprintln!("error: could not listen on UDP port {port}: {e}");
            std::process::exit(1);
        }
    };
    let Some(last) = port.checked_add(WORKERS) else {
        eprintln!("error: port {port} leaves no room for {WORKERS} worker ports after it");
        std::process::exit(1);
    };
    let main = bind(port);
    let sockets: Vec<UdpSocket> = (port + 1..=last).map(bind).collect();
    println!(
        "listening on UDP port {port}, with {WORKERS} workers on UDP ports {}-{last}",
        port + 1
    );

    // A scope lets the threads borrow the runtime and the queue without copying them.
    // Each worker owns a clone of the state and its socket; the main loop runs on this thread.
    let runtime = &server.runtime;
    let queue = Queue::new();
    let queue = &queue;
    thread::scope(|scope| {
        for socket in sockets {
            let mut state = server.state.clone();
            scope.spawn(move || runtime.worker(&mut state, &socket, queue));
        }
        runtime.main_loop(&main, queue)
    });
}

impl<S> Runtime<S> {
    // The main thread: REQUEST_ID and HEARTBEAT only. Never runs a function.
    fn main_loop(&self, socket: &UdpSocket, queue: &Queue<Job>) -> ! {
        let mut buf = vec![0u8; udp::MAX_DATAGRAM + 1];
        loop {
            let (from, header, packet) =
                match udp::recv_packet(socket, &mut buf, Duration::from_secs(3600)) {
                    Ok(Some(received)) => received,
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("warning: main socket: {e}");
                        continue;
                    }
                };
            let (header, reply) = match packet {
                Packet::RequestId { counter } => {
                    // A repeat (the ID reply was lost) gets the same ID and isn't queued again.
                    let (id, new) = self.requests.open(header.client, counter);
                    if new && trace::server_on() {
                        trace::server_event(id, trace::QUEUED, trace::now_ns());
                    }
                    if new {
                        queue.push(Job {
                            id,
                            client: header.client,
                            counter,
                            from,
                        });
                    }
                    (
                        Header {
                            client: header.client,
                            id,
                        },
                        Packet::Id { counter },
                    )
                }
                Packet::Heartbeat => {
                    let (status, port) =
                        self.requests
                            .with_progress(header.id, |progress| match progress {
                                None => (STATUS_ERROR, 0),
                                Some(Progress::Queued) => (STATUS_QUEUED, 0),
                                Some(Progress::Assigned(port)) => (STATUS_READY, *port),
                                Some(_) => (STATUS_IN_PROGRESS, 0),
                            });
                    (header, Packet::Status { status, port })
                }
                _ => continue,
            };
            if let Err(e) = udp::send_packet(socket, from, header, &reply) {
                eprintln!("warning: reply to {from}: {e}");
            }
        }
    }

    // A worker: takes jobs from the queue one at a time, forever.
    fn worker(&self, state: &mut S, socket: &UdpSocket, queue: &Queue<Job>) -> ! {
        let port = socket.local_addr().map_or(0, |addr| addr.port());
        loop {
            let job = queue.pop();
            if let Err(e) = self.serve_job(state, socket, port, &job) {
                eprintln!("warning: request {} from {}: {e}", job.id, job.from);
            }
            self.requests.close(job.id, job.client, job.counter);
        }
    }

    // One request: READY, the call, run it, the reply.
    fn serve_job(&self, state: &mut S, socket: &UdpSocket, port: u16, job: &Job) -> io::Result<()> {
        let header = Header {
            client: job.client,
            id: job.id,
        };
        self.requests.set(job.id, Progress::Assigned(port));
        if trace::server_on() {
            trace::server_event(job.id, trace::ASSIGNED, trace::now_ns());
        }
        udp::send_packet(
            socket,
            job.from,
            header,
            &Packet::Ready {
                counter: job.counter,
                port,
            },
        )?;
        let body = udp::recv_message(socket, job.from, header, CALL_WAIT)?;
        // When the whole call (data included) had arrived. Only used when tracing.
        let received = if trace::server_on() {
            trace::now_ns()
        } else {
            0
        };

        // The call is pack([name, id, args...]), as over TCP. The ID must be the one in the header.
        let (params, unpack_ns) = unpack_call(&body);
        let call = params.as_deref().and_then(|params| match params {
            [Param::U8s(name), args @ ..] => Some((std::str::from_utf8(name).ok()?, args)),
            _ => None,
        });
        let reply = match call {
            Some((name, args)) if name != "request_id" && slot(name).is_some() => {
                match self.issued_id(args) {
                    Some((id, args)) if id == job.id => {
                        self.requests.set(id, Progress::InProgress);
                        let finished =
                            self.run_call(state, id, name, args, received, unpack_ns);
                        self.requests.set(id, Progress::Sending);
                        match finished {
                            Progress::Done(results) => Self::ok_reply_traced(id, &results),
                            _ => vec![STATUS_FAILED],
                        }
                    }
                    _ => vec![STATUS_ERROR],
                }
            }
            _ => vec![STATUS_ERROR],
        };

        // S4 as the reply starts going out, S5 when its last piece first goes out, and the ack
        // when every piece is acked (udp_design.md section 10).
        let tracing = trace::server_on();
        if tracing {
            trace::server_event(job.id, trace::RESULT_START, trace::now_ns());
        }
        udp::send_message(socket, job.from, header, reply, || {
            if tracing {
                trace::server_event(job.id, trace::RESULT_SENT, trace::now_ns());
            }
        })?;
        if tracing {
            trace::server_event(job.id, trace::ACK_RECEIVED, trace::now_ns());
        }
        Ok(())
    }
}
