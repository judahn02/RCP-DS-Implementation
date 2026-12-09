// The TCP front end: any worker thread accepts a connection, answers the one message on it,
// and closes it. The parts shared with UDP (function slots, request table, run_call) are in
// rpc_runtime_server.rs.
//
// A client opens a connection, sends one request, and closes it.
// How messages are framed on the wire is up to the transport (src/transport/).
// Every reply body is one status byte (see stubs.rs), followed by pack(results) when the status is OK.
//
//   pack([U8s("request_id")])
//       -> OK + [I32(new id)]
//   pack([U8s(function name), I32(id), parameters...])
//       -> ACCEPTED. The function runs and its result is kept until a heartbeat collects it.
//   pack([U8s("heartbeat"), I32(id)])
//       -> IN_PROGRESS, or ERROR for an unknown or already collected id
//       -> OK + results, or FAILED. The client then sends pack([U8s("ack"), I32(id)])
//          on the same connection and the entry is deleted. Without the ack it is kept,
//          so a later heartbeat sends it again.

use std::io;
use std::thread;

use super::{Progress, RpcServer, Runtime, slot, unpack_call};
use crate::stubs::{
    Param, STATUS_ACCEPTED, STATUS_ERROR, STATUS_FAILED, STATUS_IN_PROGRESS, unpack,
};
use crate::trace;
use crate::transport::{Connection, Listener};

// Starts the worker threads. Runs until the process is stopped.
pub(super) fn serve<S: Clone + Send>(server: &RpcServer<S>) {
    // this is a bad solution!! I needed the redundancy for now until the switch to udp

    let port = server.runtime.port;
    let listener = match Listener::bind(port) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("error: could not listen on port {port}: {e}");
            std::process::exit(1);
        }
    };

    // Thread pool: 2 <= workers < core count, and at least 2 on small machines.
    let cores = thread::available_parallelism().map_or(2, |n| n.get());
    let workers = (cores - 1).max(2);
    println!("listening on port {port} with {workers} worker threads");

    // Each worker waits for a connection and serves it until the client disconnects.
    // A scope lets the threads borrow the runtime and listener without copying them.
    // Each thread owns a clone of the state; handlers on that thread get &mut to it.
    let runtime = &server.runtime;
    let listener = &listener;
    thread::scope(|scope| {
        for _ in 0..workers {
            let mut state = server.state.clone();
            scope.spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((conn, addr)) => {
                            if let Err(e) = runtime.serve(&mut state, conn) {
                                eprintln!("warning: connection {addr}: {e}");
                            }
                        }
                        Err(e) => eprintln!("warning: accept failed: {e}"),
                    }
                }
            });
        }
    });
}

impl<S> Runtime<S> {
    // Reads one request from the connection and answers it.
    fn serve(&self, state: &mut S, mut conn: Connection) -> io::Result<()> {
        // Connected and closed without sending a request: nothing to do.
        let Some(body) = conn.recv()? else {
            return Ok(());
        };
        // When the whole request (data included) had arrived. Only used when tracing.
        let received = if trace::server_on() {
            trace::now_ns()
        } else {
            0
        };

        let (params, unpack_ns) = unpack_call(&body);
        let request = params.as_deref().and_then(|params| match params {
            [Param::U8s(name), args @ ..] => Some((std::str::from_utf8(name).ok()?, args)),
            _ => None,
        });
        let Some((name, args)) = request else {
            return conn.send(&[STATUS_ERROR]);
        };

        match name {
            // request_id hands out IDs, so it is the one call that doesn't carry one.
            "request_id" => {
                let reply = match self.dispatch(state, name, args) {
                    Some(results) => Self::ok_reply(&results),
                    None => vec![STATUS_ERROR],
                };
                let status = conn.send(&reply);
                conn.close();
                status
            }
            // Closed here so every way out of heartbeat() (error, progress, result + ack) closes it.
            "heartbeat" => {
                let status = self.heartbeat(&mut conn, args, received);
                conn.close();
                status
            }
            _ => self.call(state, &mut conn, name, args, received, unpack_ns),
        }
    }

    // Accepts a function call, then runs it. The result waits in progress for a heartbeat.
    // received: when the call had been read, unpack_ns: how long unpacking it took (for tracing).
    fn call(
        &self,
        state: &mut S,
        conn: &mut Connection,
        name: &str,
        args: &[Param],
        received: u64,
        unpack_ns: u64,
    ) -> io::Result<()> {
        let Some((id, args)) = self.issued_id(args) else {
            return conn.send(&[STATUS_ERROR]);
        };
        if slot(name).is_none() {
            return conn.send(&[STATUS_ERROR]);
        }

        // A repeated ID is not run again.
        if !self.requests.start(id) {
            return conn.send(&[STATUS_ACCEPTED]);
        }

        // The client may close right after sending, so a failed write is ignored.
        // Close the connection now so the client isn't held open while the function runs.
        let _ = conn.send(&[STATUS_ACCEPTED]);
        conn.close();

        let finished = self.run_call(state, id, name, args, received, unpack_ns);
        self.requests.finish(id, finished);
        Ok(())
    }

    // Reports a request's progress. A finished result is sent once, then deleted after the client acks it.
    // received: when the heartbeat had been read (for tracing).
    fn heartbeat(&self, conn: &mut Connection, args: &[Param], received: u64) -> io::Result<()> {
        let Some((id, [])) = self.issued_id(args) else {
            return conn.send(&[STATUS_ERROR]);
        };

        // Build the reply under the lock, then release it before any network I/O.
        let (reply, needs_ack) = self.requests.with_progress(id, |progress| match progress {
            None => (vec![STATUS_ERROR], false),
            Some(Progress::InProgress) => (vec![STATUS_IN_PROGRESS], false),
            // Packed here, after S4 (the heartbeat arriving), so inside metric 4.
            Some(Progress::Done(results)) => (Self::ok_reply_traced(id, results), true),
            Some(Progress::Failed) => (vec![STATUS_FAILED], true),
        });
        conn.send(&reply)?;
        if !needs_ack {
            return Ok(());
        }
        // Only the heartbeat that collects the result is traced.
        if trace::server_on() {
            trace::server_event(id, trace::RESULT_START, received);
            trace::server_event(id, trace::RESULT_SENT, trace::now_ns());
        }

        let Some(ack) = conn.recv()? else {
            return Ok(());
        };
        let acked = matches!(unpack(&ack).as_deref(),
            Some([Param::U8s(name), Param::I32(acked_id)]) if &**name == b"ack" && *acked_id == id);
        if acked {
            if trace::server_on() {
                trace::server_event(id, trace::ACK_RECEIVED, trace::now_ns());
            }
            self.requests.remove(id);
        }
        Ok(())
    }
}
