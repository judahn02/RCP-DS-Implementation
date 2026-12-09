use std::io;
use std::thread;

use super::requests::{Progress, RequestTable};
use super::slots::{Handler, SLOT_COUNT, slot};

use crate::stubs::{
    Param, STATUS_ACCEPTED, STATUS_ERROR, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_OK, pack,
    unpack,
};
use crate::trace;
use crate::transport::{Connection, Listener};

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

// Built-in functions get the runtime instead, so they can use its request table.
type Builtin<S> = fn(&Runtime<S>, &[Param]) -> Option<Box<[Param]>>;

// A slot holds either a built-in or a function attached by link().
enum Slot<S> {
    Builtin(Builtin<S>),
    Linked(Handler<S>),
}

// Written out by hand: #[derive(Clone, Copy)] would wrongly require S itself to be Copy.
// A slot only holds a function pointer, which is always Copy.
impl<S> Clone for Slot<S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S> Copy for Slot<S> {}

// Default handler: accepts any parameters and reports an error to the request sender.
fn error<S>(_state: &mut S, _params: &[Param]) -> Option<Box<[Param]>> {
    None
}

pub struct RpcServer<S> {
    runtime: Runtime<S>,
    // The state attached in new(). It is never used directly:
    // each worker thread gets its own clone when initiate() starts.
    state: S,
}

// The parts every worker thread uses together, through a shared reference.
// The attached state is kept apart from them so that each thread can own its clone.
struct Runtime<S> {
    port: u16,
    handlers: [Slot<S>; SLOT_COUNT],
    // Request IDs and where each request is (see requests.rs).
    requests: RequestTable,
}

// Clone: each worker thread gets its own copy of the state (what a copy shares is up to S).
// Send: each copy is moved into its thread.
impl<S: Clone + Send> RpcServer<S> {
    pub fn new(port: u16, state: S) -> RpcServer<S> {
        // Every slot starts as error until link() attaches a real function.
        let mut handlers = [Slot::Linked(error::<S> as Handler<S>); SLOT_COUNT];
        handlers[0] = Slot::Builtin(Runtime::request_id);
        RpcServer {
            runtime: Runtime {
                port,
                handlers,
                requests: RequestTable::new(),
            },
            state,
        }
    }

    // Registers handler so clients can call it by name.
    pub fn link(&mut self, name: &str, handler: Handler<S>) {
        match slot(name) {
            Some(0) => eprintln!(
                "warning: link(): '{name}' is built in and can't be replaced, ignoring it"
            ),
            Some(i) => self.runtime.handlers[i] = Slot::Linked(handler),
            None => eprintln!("warning: link(): no slot for function '{name}', ignoring it"),
        }
    }

    // Starts serving requests. Runs until the process is stopped.
    pub fn initiate(&self) {
        // this is a bad solution!! I needed the redundancy for now until the switch to udp

        let port = self.runtime.port;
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
        let runtime = &self.runtime;
        let listener = &listener;
        thread::scope(|scope| {
            for _ in 0..workers {
                let mut state = self.state.clone();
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
}

impl<S> Runtime<S> {
    // Accepts any parameters and returns the next request ID: 0, 1, 2, ...
    fn request_id(&self, _params: &[Param]) -> Option<Box<[Param]>> {
        Some([Param::I32(self.requests.new_id())].into())
    }

    // Runs the function registered under name. Unknown names get an error.
    fn dispatch(&self, state: &mut S, name: &str, params: &[Param]) -> Option<Box<[Param]>> {
        match self.handlers[slot(name)?] {
            Slot::Builtin(f) => f(self, params),
            Slot::Linked(f) => f(state, params),
        }
    }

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

        let params = unpack(&body);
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
            _ => self.call(state, &mut conn, name, args, received),
        }
    }

    // Accepts a function call, then runs it. The result waits in progress for a heartbeat.
    // received: when the call had been read (for tracing).
    fn call(
        &self,
        state: &mut S,
        conn: &mut Connection,
        name: &str,
        args: &[Param],
        received: u64,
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

        if trace::server_on() {
            trace::server_event(id, trace::CALL_RECEIVED, received);
            trace::server_event(id, trace::HANDLER_START, trace::now_ns());
        }
        let finished = match self.dispatch(state, name, args) {
            Some(results) => Progress::Done(results),
            None => Progress::Failed,
        };
        // Taken before finish(): once the result is stored, a heartbeat can collect it,
        // and its timestamp must not come before this one.
        if trace::server_on() {
            trace::server_event(id, trace::HANDLER_DONE, trace::now_ns());
        }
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
            Some(Progress::Done(results)) => (Self::ok_reply(results), true),
            Some(Progress::Failed) => (vec![STATUS_FAILED], true),
        });
        conn.send(&reply)?;
        if !needs_ack {
            return Ok(());
        }
        // Only the heartbeat that collects the result is traced.
        if trace::server_on() {
            trace::server_event(id, trace::RESULT_HEARTBEAT, received);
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

    // Splits off the request ID at the front of args, if it is one request_id handed out.
    fn issued_id<'a>(&self, args: &'a [Param]) -> Option<(i32, &'a [Param])> {
        let (Param::I32(id), rest) = args.split_first()? else {
            return None;
        };
        self.requests.is_issued(*id).then_some((*id, rest))
    }

    fn ok_reply(results: &[Param]) -> Vec<u8> {
        [&[STATUS_OK][..], &pack(results)].concat()
    }
}
