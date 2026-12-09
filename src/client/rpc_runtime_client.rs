use std::io;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use crate::stubs::{
    FromResult, Param, STATUS_ACCEPTED, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_OK, ToParams, pack, unpack,
};
use crate::trace::now_ns;
use crate::transport::{self, Connection};

// Heartbeats start fast and slow down while the function is still running.
const FIRST_HEARTBEAT: Duration = Duration::from_millis(5);
const MAX_HEARTBEAT: Duration = Duration::from_millis(500);
// A call gives up if the result isn't ready after this long.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct RpcClient {
    addr: SocketAddr,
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
    // function new, when it returns error, does not leave a port open.
    // Each request opens its own connection, so new only checks that the server is reachable.
    pub fn new(host: &str, port: u16) -> Result<RpcClient, RpcError> {
        Ok(RpcClient { addr: transport::find_server(host, port)? })
    }

    // args is a tuple of the function's arguments; the result is written into out.
    pub fn call<A: ToParams, R: FromResult>(&self, name: &str, args: A, out: &mut R) -> Result<(), RpcError> {
        self.call_traced(name, args, out, None)
    }

    // Like call(), and if trace is given, fills it in with the call's timestamps (see CallTrace).
    pub fn call_traced<A: ToParams, R: FromResult>(
        &self,
        name: &str,
        args: A,
        out: &mut R,
        mut trace: Option<&mut CallTrace>,
    ) -> Result<(), RpcError> {
        // request a request id
        if let Some(t) = trace.as_deref_mut() {
            t.request_id_start = now_ns();
        }
        let id = match self.request(&[Param::U8s(b"request_id".as_slice().into())])? {
            (STATUS_OK, results) => match &*results {
                [Param::I32(id)] => *id,
                _ => return Err(RpcError::BadReply),
            },
            _ => return Err(RpcError::Rejected),
        };
        if let Some(t) = trace.as_deref_mut() {
            t.req_id = id;
        }

        // send request: [name, id, arguments...]
        let mut request = vec![Param::U8s(name.as_bytes().into()), Param::I32(id)];
        request.extend(args.to_params());
        let mut conn = transport::connect(&self.addr)?;
        if let Some(t) = trace.as_deref_mut() {
            t.call_sent = now_ns();
        }
        conn.send(&pack(&request))?;
        if Self::read_reply(&mut conn)?.0 != STATUS_ACCEPTED {
            return Err(RpcError::Rejected);
        }

        // in a loop, heartbeat until the result is received.
        // If a heartbeat gets no answer, the error goes back to the caller.
        let heartbeat = [Param::U8s(b"heartbeat".as_slice().into()), Param::I32(id)];
        let ack = pack(&[Param::U8s(b"ack".as_slice().into()), Param::I32(id)]);
        let started = Instant::now();
        let mut wait = FIRST_HEARTBEAT;
        loop {
            let mut conn = transport::connect(&self.addr)?;
            if let Some(t) = trace.as_deref_mut() {
                t.heartbeat_sent = now_ns();
                t.heartbeats += 1;
            }
            conn.send(&pack(&heartbeat))?;
            let (status, results) = Self::read_reply(&mut conn)?;
            match status {
                STATUS_IN_PROGRESS => {}
                STATUS_OK | STATUS_FAILED => {
                    if let Some(t) = trace.as_deref_mut() {
                        t.result_received = now_ns();
                    }
                    // Tell the server it can delete the result.
                    conn.send(&ack)?;
                    if let Some(t) = trace.as_deref_mut() {
                        t.ack_sent = now_ns();
                    }
                    if status == STATUS_FAILED {
                        return Err(RpcError::Failed);
                    }
                    return if out.write_from(&results) { Ok(()) } else { Err(RpcError::BadReply) };
                }
                _ => return Err(RpcError::Rejected),
            }
            if started.elapsed() > CALL_TIMEOUT {
                return Err(RpcError::Timeout);
            }
            thread::sleep(wait);
            wait = (wait * 2).min(MAX_HEARTBEAT);
        }
    }

    // Sends one message on a fresh connection and returns the reply.
    fn request(&self, params: &[Param]) -> Result<(u8, Box<[Param]>), RpcError> {
        let mut conn = transport::connect(&self.addr)?;
        conn.send(&pack(params))?;
        Self::read_reply(&mut conn)
    }

    // A reply is a status byte, then the packed results.
    fn read_reply(conn: &mut Connection) -> Result<(u8, Box<[Param]>), RpcError> {
        let Some(reply) = conn.recv()? else {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "server closed without replying").into());
        };
        let Some((&status, results)) = reply.split_first() else { return Err(RpcError::BadReply) };
        let results = unpack(results).ok_or(RpcError::BadReply)?;
        Ok((status, results))
    }
}
