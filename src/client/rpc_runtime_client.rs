// The shared part of the client runtime: RpcClient, CallTrace, RpcError. How a call travels
// is up to the front end the build picked: call_tcp.rs by default, call_udp.rs with the udp feature
// (udp_design.md), call_tcp2.rs with the tcp2 feature (tcp2_design.md).

use std::io;
use std::time::Duration;

use crate::stubs::{FromResult, ToParams};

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
}

impl From<io::Error> for RpcError {
    fn from(e: io::Error) -> Self {
        RpcError::Io(e)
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
