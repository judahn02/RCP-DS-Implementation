// The TCP front end of the client: every step of a call (request_id, the call, each heartbeat)
// opens its own connection. The parts shared with UDP (RpcClient, CallTrace, RpcError) are in
// rpc_runtime_client.rs.

use std::io;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use super::{CALL_TIMEOUT, CallTrace, RpcError};
use crate::stubs::{
    Param, STATUS_ACCEPTED, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_OK, pack, pack_joined, unpack,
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
        // Pack the arguments first, before B1, as every transport does, so packing is timed the
        // same way under each. [name, id] goes in front once the ID is known.
        let packed_args = pack(&args);
        drop(args);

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
        let head = [Param::U8s(name.as_bytes().into()), Param::I32(id)];
        let request = pack_joined(&head, &packed_args);
        drop(packed_args);
        let mut conn = transport::connect(&self.addr)?;
        if let Some(t) = trace.as_deref_mut() {
            t.call_sent = now_ns();
        }
        conn.send(&request)?;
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
            let reply = Self::read_raw(&mut conn)?;
            match reply[0] {
                STATUS_IN_PROGRESS => {}
                status @ (STATUS_OK | STATUS_FAILED) => {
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
                    // Unpacked only now, after B5, as under UDP and tcp2.
                    return unpack(&reply[1..]).ok_or(RpcError::BadReply);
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
        let reply = Self::read_raw(conn)?;
        let results = unpack(&reply[1..]).ok_or(RpcError::BadReply)?;
        Ok((reply[0], results))
    }

    // The reply as it came, status byte first (so never empty), with the results still packed.
    fn read_raw(conn: &mut Connection) -> Result<Vec<u8>, RpcError> {
        let Some(reply) = conn.recv()? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed without replying",
            )
            .into());
        };
        if reply.is_empty() {
            return Err(RpcError::BadReply);
        }
        Ok(reply)
    }
}
