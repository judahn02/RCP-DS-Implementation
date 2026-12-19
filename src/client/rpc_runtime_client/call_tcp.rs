// The TCP front end of the client: every step of a call (request_id, the call, each heartbeat)
// opens its own connection. The parts shared with UDP (RpcClient, CallTrace, RpcError) are in
// rpc_runtime_client.rs.

use std::io;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use super::{CALL_TIMEOUT, CallTrace, RpcError, pack_traced, unpack_traced};
use crate::stubs::{
    Param, STATUS_ACCEPTED, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_OK, pack,
};
use crate::trace::now_ns;
use crate::transport::{self, Connection};

// Heartbeats start fast and slow down while the function is still running.
const FIRST_HEARTBEAT: Duration = Duration::from_millis(5);
const MAX_HEARTBEAT: Duration = Duration::from_millis(500);

// How this client reaches the server.
pub(super) struct Link {
    addr: SocketAddr,
}

impl Link {
    // Each request opens its own connection, so this only checks that the server is reachable.
    // When it returns an error, it doesn't leave a port open.
    pub(super) fn open(host: &str, port: u16) -> Result<Link, RpcError> {
        Ok(Link {
            addr: transport::find_server(host, port)?,
        })
    }

    // Runs one call: gets a request ID, sends [name, id, args...], heartbeats until the result
    // is in, and acks it. Returns the results, or the error the server gave.
    pub(super) fn exchange(
        &mut self,
        name: &str,
        args: Vec<Param>,
        mut trace: Option<&mut CallTrace>,
    ) -> Result<Box<[Param]>, RpcError> {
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
        request.extend(args);
        let mut conn = transport::connect(&self.addr)?;
        if let Some(t) = trace.as_deref_mut() {
            t.call_sent = now_ns();
        }
        conn.send(&pack_traced(&request, &mut trace)?)?;
        if Self::read_reply(&mut conn, &mut None)?.0 != STATUS_ACCEPTED {
            return Err(RpcError::Rejected);
        }

        // in a loop, heartbeat until the result is received.
        // If a heartbeat gets no answer, the error goes back to the caller.
        let heartbeat = [Param::U8s(b"heartbeat".as_slice().into()), Param::I32(id)];
        let ack = pack(&[Param::U8s(b"ack".as_slice().into()), Param::I32(id)])?;
        let started = Instant::now();
        let mut wait = FIRST_HEARTBEAT;
        loop {
            let mut conn = transport::connect(&self.addr)?;
            if let Some(t) = trace.as_deref_mut() {
                t.heartbeat_sent = now_ns();
                t.heartbeats += 1;
            }
            conn.send(&pack(&heartbeat)?)?;
            let (status, results) = Self::read_reply(&mut conn, &mut trace)?;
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
                    return Ok(results);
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
        conn.send(&pack(params)?)?;
        Self::read_reply(&mut conn, &mut None)
    }

    // A reply is a status byte, then the packed results. trace, if given, gets the unpacking time.
    fn read_reply(
        conn: &mut Connection,
        trace: &mut Option<&mut CallTrace>,
    ) -> Result<(u8, Box<[Param]>), RpcError> {
        let Some(reply) = conn.recv()? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed without replying",
            )
            .into());
        };
        let Some((&status, results)) = reply.split_first() else {
            return Err(RpcError::BadReply);
        };
        let results = unpack_traced(results, trace).ok_or(RpcError::BadReply)?;
        Ok((status, results))
    }
}
