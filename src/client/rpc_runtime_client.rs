// The shared part of the client runtime: RpcClient, CallTrace, RpcError. How a call travels
// is up to the front end the build picked: call_tcp.rs by default, call_udp.rs with the udp feature
// (udp_design.md), call_tcp2.rs with the tcp2 feature (tcp2_design.md).

use std::io;
use std::time::Duration;

use crate::stubs::{FromResult, PackError, Param, ToParams, pack, unpack};
use crate::trace::now_ns;

// The front ends.
#[cfg(not(any(feature = "udp", feature = "tcp2")))]
mod call_tcp;
#[cfg(not(any(feature = "udp", feature = "tcp2")))]
use call_tcp::Link;
#[cfg(feature = "tcp2")]
mod call_tcp2;
#[cfg(feature = "tcp2")]
use call_tcp2::Link;
#[cfg(feature = "udp")]
mod call_udp;
#[cfg(feature = "udp")]
use call_udp::Link;

// A call gives up if the result isn't ready after this long.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct RpcClient {
    // How this client reaches the server (the front end's own state).
    link: Link,
}

// Timestamps from one call, for tracing (B1..B5 in testing.md), as wall-clock ns.
#[derive(Clone, Copy)]
pub struct CallTrace {
    pub req_id: i32,            // -1 until the server hands out an ID
    pub request_id_start: u64,  // B1: before connecting to ask for a request ID
    pub call_sent: u64,         // B2: connected, the call starts going out
    pub heartbeat_sent: u64,    // B3: connected, the last heartbeat starts going out
    pub result_received: u64,   // B4: the whole response has been read
    pub ack_sent: u64,          // B5: the ack has been written
    pub heartbeats: u16,
    pub pack_ns: u32,           // how long packing the call took (stubs.rs pack)
    pub unpack_ns: u32,         // how long unpacking the reply's results took (stubs.rs unpack)
    pub call_bytes: u32,        // the packed call's size
    pub reply_bytes: u32,       // the reply's size: the status byte + the packed results
}

impl Default for CallTrace {
    fn default() -> Self {
        CallTrace {
            req_id: -1,
            request_id_start: 0,
            call_sent: 0,
            heartbeat_sent: 0,
            result_received: 0,
            ack_sent: 0,
            heartbeats: 0,
            pack_ns: 0,
            unpack_ns: 0,
            call_bytes: 0,
            reply_bytes: 0,
        }
    }
}

#[derive(Debug)]
pub enum RpcError {
    // Couldn't connect, send, or receive.
    Io(#[allow(dead_code)] io::Error), // only read through Debug, which the unused-field check ignores
    // The server rejected the request: unknown function, bad request ID, or malformed message.
    Rejected,
    // The function ran on the server and failed, e.g. it got the wrong parameter types.
    Failed,
    // The server's reply couldn't be read, or the result doesn't fit in out.
    BadReply,
    // The result wasn't ready within CALL_TIMEOUT.
    Timeout,
    // A parameter is too big to pack (over 4 GiB in the length format).
    TooLarge,
}

impl From<io::Error> for RpcError {
    fn from(e: io::Error) -> Self {
        RpcError::Io(e)
    }
}

impl From<PackError> for RpcError {
    fn from(_: PackError) -> Self {
        RpcError::TooLarge
    }
}

impl RpcClient {
    // Checks that the server is reachable. When it returns an error, it doesn't leave a port open.
    pub fn new(host: &str, port: u16) -> Result<RpcClient, RpcError> {
        Ok(RpcClient { link: Link::open(host, port)? })
    }

    // args is a tuple of the function's arguments; the result is written into out.
    // &mut self: one call at a time per client.
    pub fn call<A: ToParams, R: FromResult>(
        &mut self,
        name: &str,
        args: A,
        out: &mut R,
    ) -> Result<(), RpcError> {
        self.call_traced(name, args, out, None)
    }

    // Like call(), and if trace is given, fills it in with the call's timestamps (see CallTrace).
    pub fn call_traced<A: ToParams, R: FromResult>(
        &mut self,
        name: &str,
        args: A,
        out: &mut R,
        trace: Option<&mut CallTrace>,
    ) -> Result<(), RpcError> {
        let results = self.link.exchange(name, args.to_params(), trace)?;
        if out.write_from(&results) { Ok(()) } else { Err(RpcError::BadReply) }
    }
}

// pack(params), and when tracing, how long that took in trace.pack_ns and the size in call_bytes.
fn pack_traced(
    params: &[Param],
    trace: &mut Option<&mut CallTrace>,
) -> Result<Box<[u8]>, PackError> {
    let Some(t) = trace.as_deref_mut() else {
        return pack(params);
    };
    let start = now_ns();
    let body = pack(params);
    t.pack_ns = ns_since(start);
    if let Ok(body) = &body {
        t.call_bytes = body.len() as u32;
    }
    body
}

// unpack(bytes), and when tracing, how long that took in trace.unpack_ns, and the reply's size
// (bytes are the packed results, after the status byte) in reply_bytes. Called for every reply
// that has results, so the last one, the call's results, is the one that stays.
fn unpack_traced(bytes: &[u8], trace: &mut Option<&mut CallTrace>) -> Option<Box<[Param]>> {
    let Some(t) = trace.as_deref_mut() else {
        return unpack(bytes);
    };
    let start = now_ns();
    let params = unpack(bytes);
    t.unpack_ns = ns_since(start);
    t.reply_bytes = 1 + bytes.len() as u32;
    params
}

fn ns_since(start: u64) -> u32 {
    now_ns().saturating_sub(start).min(u32::MAX as u64) as u32
}
