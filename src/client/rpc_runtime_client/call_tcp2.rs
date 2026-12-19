// The tcp2 front end of the client (tcp2_design.md): one TCP connection to the server, kept open.
// A call is one frame out (id, pack([name, args...])) and one frame back (id, status + results).
// The parts shared with the other transports (RpcClient, CallTrace, RpcError) are in
// rpc_runtime_client.rs.
//
// If the connection breaks during a call, it reconnects and sends the call once more. That's safe
// because the bridge's calls (read, write, flush) give the same result when run twice.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};

use super::{CALL_TIMEOUT, CallTrace, RpcError, pack_traced, unpack_traced};
use crate::stubs::{Param, STATUS_FAILED, STATUS_OK};
use crate::trace::now_ns;
use crate::transport::tcp2::{self, HELLO_WAIT};

// How this client reaches the server.
pub(super) struct Link {
    addr: SocketAddr,
    stream: Option<TcpStream>, // None after a failure, until the next call reconnects
    next_id: i32,              // from the connection's hello: base, base + 1, ...
}

// How one attempt at a call failed.
enum Failure {
    // The connection broke (or couldn't be made): worth reconnecting and trying again.
    Connection(io::Error),
    // Anything else: the server answered with an error, or took longer than CALL_TIMEOUT.
    Call(RpcError),
}

impl Link {
    // Connects now, so a missing server or a server built for another transport shows up at
    // startup. A name like localhost can have several addresses; the first one that works is kept.
    pub(super) fn open(host: &str, port: u16) -> Result<Link, RpcError> {
        let mut last_error = io::Error::new(io::ErrorKind::NotFound, "host has no address");
        for addr in (host, port).to_socket_addrs()? {
            match connect(addr) {
                Ok((stream, base)) => {
                    return Ok(Link {
                        addr,
                        stream: Some(stream),
                        next_id: base,
                    });
                }
                Err(e) => last_error = e,
            }
        }
        Err(last_error.into())
    }

    // Runs one call: sends [name, args...] and waits for the result.
    pub(super) fn exchange(
        &mut self,
        name: &str,
        args: Vec<Param>,
        mut trace: Option<&mut CallTrace>,
    ) -> Result<Box<[Param]>, RpcError> {
        let mut request = vec![Param::U8s(name.as_bytes().into())];
        request.extend(args);
        let body = pack_traced(&request, &mut trace)?;

        // Only a connection that was working when the call started is worth a second try: if
        // there was none, this attempt has just failed to connect, and so would the next.
        let was_connected = self.stream.is_some();
        let failure = match self.attempt(&body, &mut trace) {
            Ok(results) => return Ok(results),
            Err(Failure::Connection(e)) if was_connected => e,
            Err(Failure::Connection(e)) => return Err(e.into()),
            Err(Failure::Call(e)) => return Err(e),
        };
        eprintln!(
            "warning: lost the connection to the server ({failure}); reconnecting to send {name} again"
        );
        match self.attempt(&body, &mut trace) {
            Ok(results) => Ok(results),
            Err(Failure::Connection(e)) => Err(e.into()),
            Err(Failure::Call(e)) => Err(e),
        }
    }

    // One try: connects if needed, sends the call frame, waits for its result frame.
    // Any failure drops the connection, since it may be in the middle of a frame.
    fn attempt(
        &mut self,
        body: &[u8],
        trace: &mut Option<&mut CallTrace>,
    ) -> Result<Box<[Param]>, Failure> {
        if self.stream.is_none() {
            let (stream, base) = connect(self.addr).map_err(Failure::Connection)?;
            self.stream = Some(stream);
            self.next_id = base;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let stream = self.stream.as_mut().unwrap();

        let reply = match send_and_wait(stream, id, body, trace) {
            Ok(reply) => reply,
            Err(e) => {
                self.stream = None;
                return Err(match e.kind() {
                    // The read timeout (CALL_TIMEOUT) ran out: the server is alive but slow, so
                    // don't send the call again.
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                        Failure::Call(RpcError::Timeout)
                    }
                    _ => Failure::Connection(e),
                });
            }
        };

        // A reply is a status byte, then the packed results when it's OK.
        let Some((&status, results)) = reply.split_first() else {
            return Err(Failure::Call(RpcError::BadReply));
        };
        match status {
            STATUS_OK => unpack_traced(results, trace).ok_or(Failure::Call(RpcError::BadReply)),
            STATUS_FAILED => Err(Failure::Call(RpcError::Failed)),
            _ => Err(Failure::Call(RpcError::Rejected)),
        }
    }
}

// Connects to addr and reads the hello. Returns the stream and the first request ID to use.
fn connect(addr: SocketAddr) -> io::Result<(TcpStream, i32)> {
    let mut stream = TcpStream::connect_timeout(&addr, HELLO_WAIT)?;
    // Send each frame right away instead of waiting to batch it (Nagle's algorithm). The buffer
    // sizes are left alone, so the kernel keeps growing them as needed.
    stream.set_nodelay(true)?;
    let base = tcp2::recv_hello(&mut stream, HELLO_WAIT)?;
    stream.set_read_timeout(Some(CALL_TIMEOUT))?;
    stream.set_write_timeout(Some(CALL_TIMEOUT))?;
    Ok((stream, base))
}

// Sends the call frame and reads frames until the one with this id. Trace points (tcp2_design.md
// section 9): B1 before the call frame, B2 = B3 once it's written, B4 = B5 once the result is read.
fn send_and_wait(
    stream: &mut TcpStream,
    id: i32,
    body: &[u8],
    trace: &mut Option<&mut CallTrace>,
) -> io::Result<Vec<u8>> {
    if let Some(t) = trace.as_deref_mut() {
        t.req_id = id;
        t.request_id_start = now_ns();
    }
    tcp2::send_frame(stream, id, body)?;
    if let Some(t) = trace.as_deref_mut() {
        t.call_sent = now_ns();
        t.heartbeat_sent = t.call_sent;
    }
    loop {
        match tcp2::recv_frame(stream)? {
            Some((got, reply)) if got == id => {
                if let Some(t) = trace.as_deref_mut() {
                    t.result_received = now_ns();
                    t.ack_sent = t.result_received;
                }
                return Ok(reply);
            }
            // A result for an earlier call. Can't happen while each failure drops the connection,
            // but skipping it is cheap.
            Some(_) => {}
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server closed the connection",
                ));
            }
        }
    }
}
