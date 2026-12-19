// The shared core of the server runtime: the function slots, the request table, and running a
// call. How requests arrive and replies leave is up to the front end the build picked (initiate()):
// serve_tcp.rs by default, serve_udp.rs with the udp feature (udp_design.md), serve_tcp2.rs with
// the tcp2 feature (tcp2_design.md).

use super::requests::{Progress, RequestTable};
use super::slots::{Handler, SLOT_COUNT, slot};

use crate::stubs::{Param, STATUS_ERROR, pack_reply, unpack};
use crate::trace;

#[cfg(any(feature = "udp", feature = "tcp2"))]
use std::collections::VecDeque;
#[cfg(any(feature = "udp", feature = "tcp2"))]
use std::sync::{Condvar, Mutex};

// The front ends.
#[cfg(not(any(feature = "udp", feature = "tcp2")))]
mod serve_tcp;
#[cfg(feature = "tcp2")]
mod serve_tcp2;
#[cfg(feature = "udp")]
mod serve_udp;

// Jobs waiting for a free worker, oldest first. Idle workers sleep on the condvar.
// Used by the UDP and tcp2 front ends, each with its own kind of job.
#[cfg(any(feature = "udp", feature = "tcp2"))]
struct Queue<J> {
    jobs: Mutex<VecDeque<J>>,
    ready: Condvar,
}

#[cfg(any(feature = "udp", feature = "tcp2"))]
impl<J> Queue<J> {
    fn new() -> Queue<J> {
        Queue {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
        }
    }

    fn push(&self, job: J) {
        self.jobs.lock().unwrap().push_back(job);
        self.ready.notify_one();
    }

    // Waits until there is a job, and takes it.
    fn pop(&self) -> J {
        let mut jobs = self.jobs.lock().unwrap();
        loop {
            if let Some(job) = jobs.pop_front() {
                return job;
            }
            jobs = self.ready.wait(jobs).unwrap();
        }
    }
}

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

    // Starts serving requests on the transport picked at build time. Runs until the process is stopped.
    pub fn initiate(&self) {
        #[cfg(not(any(feature = "udp", feature = "tcp2")))]
        serve_tcp::serve(self);
        #[cfg(feature = "udp")]
        serve_udp::serve(self);
        #[cfg(feature = "tcp2")]
        serve_tcp2::serve(self);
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

    // Runs a call that has been accepted and returns how it ended: Done(results) or Failed.
    // Writes the trace events around the handler. received: when the whole call had arrived.
    // unpack_ns: how long unpacking the call took (from unpack_call).
    fn run_call(
        &self,
        state: &mut S,
        id: i32,
        name: &str,
        args: &[Param],
        received: u64,
        unpack_ns: u64,
    ) -> Progress {
        if trace::server_on() {
            trace::server_event(id, trace::CALL_RECEIVED, received);
            trace::server_event(id, trace::UNPACK_CALL, unpack_ns);
            trace::server_event(id, trace::HANDLER_START, trace::now_ns());
        }
        let finished = match self.dispatch(state, name, args) {
            Some(results) => Progress::Done(results),
            None => Progress::Failed,
        };
        // Taken before returning, so before the front end stores or sends the result: once it's
        // out, the client can have it, and that timestamp must not come before this one.
        if trace::server_on() {
            trace::server_event(id, trace::HANDLER_DONE, trace::now_ns());
        }
        finished
    }

    // Splits off the request ID at the front of args, if it is one request_id handed out.
    #[cfg_attr(feature = "tcp2", allow(dead_code))] // tcp2 calls carry no issued ID
    fn issued_id<'a>(&self, args: &'a [Param]) -> Option<(i32, &'a [Param])> {
        let (Param::I32(id), rest) = args.split_first()? else {
            return None;
        };
        self.requests.is_issued(*id).then_some((*id, rest))
    }

    // STATUS_OK and the packed results, or STATUS_ERROR if they are too big to pack.
    fn ok_reply(results: &[Param]) -> Vec<u8> {
        pack_reply(results).unwrap_or_else(|_| vec![STATUS_ERROR])
    }

    // ok_reply for call id's results. When tracing, records how long it took as PACK_REPLY.
    fn ok_reply_traced(id: i32, results: &[Param]) -> Vec<u8> {
        if !trace::server_on() {
            return Self::ok_reply(results);
        }
        let start = trace::now_ns();
        let reply = Self::ok_reply(results);
        trace::server_event(id, trace::PACK_REPLY, trace::now_ns().saturating_sub(start));
        reply
    }
}

// Unpacks a call's body. When tracing, also returns how long that took in ns (0 when not), for
// run_call to record as UNPACK_CALL once the call's ID is known.
fn unpack_call(body: &[u8]) -> (Option<Box<[Param]>>, u64) {
    if !trace::server_on() {
        return (unpack(body), 0);
    }
    let start = trace::now_ns();
    let params = unpack(body);
    (params, trace::now_ns().saturating_sub(start))
}
