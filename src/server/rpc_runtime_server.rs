// The shared core of the server runtime: the function slots, the request table, and running a
// call. How requests arrive and replies leave is up to the front end the build picked (initiate()):
// serve_tcp.rs by default, serve_udp.rs with the udp feature (see udp_design.md).

use super::requests::{Progress, RequestTable};
use super::slots::{Handler, SLOT_COUNT, slot};

use crate::stubs::{Param, STATUS_OK, pack};
use crate::trace;

// The front ends.
#[cfg(not(feature = "udp"))]
mod serve_tcp;
#[cfg(feature = "udp")]
mod serve_udp;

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
        #[cfg(not(feature = "udp"))]
        serve_tcp::serve(self);
        #[cfg(feature = "udp")]
        serve_udp::serve(self);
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
    fn run_call(
        &self,
        state: &mut S,
        id: i32,
        name: &str,
        args: &[Param],
        received: u64,
    ) -> Progress {
        if trace::server_on() {
            trace::server_event(id, trace::CALL_RECEIVED, received);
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
