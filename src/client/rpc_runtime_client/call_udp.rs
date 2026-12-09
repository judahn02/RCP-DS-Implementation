// The UDP front end of the client (udp_design.md sections 6 and 7). One socket for the client's
// whole life and one thread: it sends, waits with a timeout, and heartbeats the server's main port
// whenever HEARTBEAT passes with no progress. The parts shared with TCP (RpcClient, CallTrace,
// RpcError) are in rpc_runtime_client.rs.
//
// One call:
//   1. REQUEST_ID (token, counter) to the main port, again every HEARTBEAT, until ID or READY
//      arrives; then heartbeats until READY (or a STATUS with the port) arrives.
//   2. The call, in pieces, to the worker's port. Done when every piece is acked, or when the
//      server shows it has the call (a heartbeat answer of IN_PROGRESS, or a reply piece).
//   3. The reply, in pieces, from the worker; the last ack tells the worker it's delivered.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use super::{CALL_TIMEOUT, CallTrace, RpcError};
use crate::stubs::{
    Param, STATUS_ERROR, STATUS_FAILED, STATUS_IN_PROGRESS, STATUS_OK, STATUS_READY, pack, pack_joined, unpack,
};
use crate::trace::now_ns;
use crate::transport::udp::{self, Ack, Header, Incoming, Outgoing, Packet};

// With no progress for this long, the client heartbeats the main port.
const HEARTBEAT: Duration = Duration::from_millis(50);
// The client gives up on a server that says nothing at all for this long.
const SERVER_SILENT: Duration = Duration::from_secs(10);

// How this client reaches the server.
pub(super) struct Link {
    socket: UdpSocket,
    // The server's main port. Workers are on the same IP, at the port READY gives.
    server: SocketAddr,
    // Random, picked once: tells the server which client a packet is from.
    client: u32,
    // One per call, so the server can tell a repeated REQUEST_ID from a new one.
    counter: u32,
}

impl Link {
    // Finds the server and checks it answers: a HEARTBEAT for ID -1, repeated every HEARTBEAT,
    // until any STATUS comes back (ERROR is the expected answer).
    // IPv4 addresses are tried first, since the server listens on IPv4.
    pub(super) fn open(host: &str, port: u16) -> Result<Link, RpcError> {
        let mut addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
        addrs.sort_by_key(|addr| !addr.is_ipv4());
        let client = rand::random::<u32>();
        let mut last_error = io::Error::new(io::ErrorKind::NotFound, "host has no address");
        for server in addrs {
            let local = if server.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let link = Link {
                socket: UdpSocket::bind(local)?,
                server,
                client,
                counter: 0,
            };
            match link.probe() {
                Ok(()) => return Ok(link),
                Err(e) => last_error = e,
            }
        }
        Err(last_error.into())
    }

    fn probe(&self) -> io::Result<()> {
        let header = Header {
            client: self.client,
            id: -1,
        };
        let mut buf = vec![0u8; udp::MAX_DATAGRAM + 1];
        let start = Instant::now();
        while start.elapsed() < SERVER_SILENT {
            udp::send_packet(&self.socket, self.server, header, &Packet::Heartbeat)?;
            let deadline = Instant::now() + HEARTBEAT;
            while let Some((from, h, packet)) = udp::recv_packet(
                &self.socket,
                &mut buf,
                deadline.saturating_duration_since(Instant::now()),
            )? {
                if from == self.server && h == header && matches!(packet, Packet::Status { .. }) {
                    return Ok(());
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the server didn't answer",
        ))
    }

    // Runs one call and returns the results, or the error the server gave.
    pub(super) fn exchange(
        &mut self,
        name: &str,
        args: Vec<Param>,
        mut trace: Option<&mut CallTrace>,
    ) -> Result<Box<[Param]>, RpcError> {
        self.counter = self.counter.wrapping_add(1);
        let counter = self.counter;
        let started = Instant::now();
        let mut heard = started; // the last time the server sent anything at all
        let mut buf = vec![0u8; udp::MAX_DATAGRAM + 1];
        let silent = || io::Error::new(io::ErrorKind::TimedOut, "the server stopped answering");
        // Pack the arguments first, before B1, as every transport does, so packing is timed the
        // same way under each. [name, id] goes in front once the ID is known.
        let packed_args = pack(&args);
        drop(args);
        if let Some(t) = trace.as_deref_mut() {
            t.request_id_start = now_ns();
        }

        // ---- 1. An ID and a worker's port ----
        let mut id: Option<i32> = None;
        let mut port: Option<u16> = None;
        while port.is_none() {
            let now = Instant::now();
            if now - started > CALL_TIMEOUT {
                return Err(RpcError::Timeout);
            }
            if now - heard > SERVER_SILENT {
                return Err(silent().into());
            }
            // Before the ID: ask (again). After: heartbeat, which answers with the port once a
            // worker has the request.
            match id {
                None => {
                    let header = Header {
                        client: self.client,
                        id: -1,
                    };
                    udp::send_packet(
                        &self.socket,
                        self.server,
                        header,
                        &Packet::RequestId { counter },
                    )?
                }
                Some(id) => {
                    let header = Header {
                        client: self.client,
                        id,
                    };
                    udp::send_packet(&self.socket, self.server, header, &Packet::Heartbeat)?;
                    if let Some(t) = trace.as_deref_mut() {
                        t.heartbeats = t.heartbeats.saturating_add(1);
                    }
                }
            }
            let deadline = now + HEARTBEAT;
            while port.is_none() {
                let left = deadline.saturating_duration_since(Instant::now());
                let Some((from, h, packet)) = udp::recv_packet(&self.socket, &mut buf, left)?
                else {
                    break;
                };
                if h.client != self.client {
                    continue;
                }
                match packet {
                    // ID and READY both carry the counter, so either one gives the ID.
                    Packet::Id { counter: c } if c == counter => {
                        id = Some(h.id);
                        heard = Instant::now();
                    }
                    Packet::Ready {
                        counter: c,
                        port: p,
                    } if c == counter => {
                        id = Some(h.id);
                        port = Some(p);
                        heard = Instant::now();
                    }
                    Packet::Status { status, port: p } if Some(h.id) == id => {
                        heard = Instant::now();
                        match status {
                            STATUS_READY => port = Some(p),
                            STATUS_ERROR => return Err(RpcError::Rejected),
                            _ => {} // QUEUED: keep waiting
                        }
                    }
                    Packet::Data { count, .. } => stale(&self.socket, from, h, count)?,
                    _ => {}
                }
            }
        }
        let (Some(id), Some(port)) = (id, port) else {
            unreachable!("the loop ends with both")
        };
        let header = Header {
            client: self.client,
            id,
        };
        let worker = SocketAddr::new(self.server.ip(), port);
        if let Some(t) = trace.as_deref_mut() {
            t.req_id = id;
            t.call_sent = now_ns();
        }

        // ---- 2 and 3. The call out, the reply back ----
        let head = [Param::U8s(name.as_bytes().into()), Param::I32(id)];
        let mut out = Outgoing::new(pack_joined(&head, &packed_args).into_vec(), Instant::now());
        drop(packed_args);
        let mut inc = Incoming::new();
        // The server has the whole call: stop sending it.
        let mut accepted = false;
        // The last time the worker sent anything for this call, the last heartbeat, and the last
        // reply piece (for re-acking a stalled reply).
        let mut progress = Instant::now();
        let mut heartbeat_at = progress;
        let mut piece_at = progress;
        loop {
            let now = Instant::now();
            if !accepted {
                for p in out.due(now) {
                    udp::send_packet(&self.socket, worker, header, &out.piece(p))?;
                }
                if out.done() {
                    accepted = true;
                    if let Some(t) = trace.as_deref_mut() {
                        t.heartbeat_sent = now_ns(); // B3 under UDP: the call is accepted
                    }
                }
            }
            if now - started > CALL_TIMEOUT {
                return Err(RpcError::Timeout);
            }
            if now - heard > SERVER_SILENT {
                return Err(silent().into());
            }
            // Nothing from the worker for HEARTBEAT: ask the main port where the request is.
            if now - progress >= HEARTBEAT && now - heartbeat_at >= HEARTBEAT {
                udp::send_packet(&self.socket, self.server, header, &Packet::Heartbeat)?;
                heartbeat_at = now;
                if let Some(t) = trace.as_deref_mut() {
                    t.heartbeats = t.heartbeats.saturating_add(1);
                }
            }
            // The reply stalled mid-way: re-ack, in case the last ack was lost.
            if inc.started() && now - piece_at >= udp::RESEND {
                udp::send_packet(&self.socket, worker, header, &Packet::Ack(inc.ack()))?;
                piece_at = now;
            }

            // Wait for the next packet, or until the next thing to do.
            let mut wake = heartbeat_at.max(progress) + HEARTBEAT;
            if !accepted {
                wake = wake.min(out.timer());
            }
            if inc.started() {
                wake = wake.min(piece_at + udp::RESEND);
            }
            let wait = wake.saturating_duration_since(Instant::now());
            let Some((from, h, packet)) = udp::recv_packet(&self.socket, &mut buf, wait)? else {
                continue;
            };
            let now = Instant::now();
            match packet {
                Packet::Ack(ack) if from == worker && h == header => {
                    heard = now;
                    progress = now;
                    if !accepted {
                        out.on_ack(ack, now);
                    }
                }
                Packet::Data {
                    piece,
                    count,
                    bytes,
                } if from == worker && h == header => {
                    heard = now;
                    progress = now;
                    piece_at = now;
                    // A reply piece means the worker had the whole call.
                    if !accepted {
                        accepted = true;
                        if let Some(t) = trace.as_deref_mut() {
                            t.heartbeat_sent = now_ns();
                        }
                    }
                    if inc.on_data(piece, count, bytes) {
                        if inc.done() {
                            if let Some(t) = trace.as_deref_mut() {
                                t.result_received = now_ns();
                            }
                        }
                        udp::send_packet(&self.socket, worker, header, &Packet::Ack(inc.ack()))?;
                        if inc.done() {
                            if let Some(t) = trace.as_deref_mut() {
                                t.ack_sent = now_ns();
                            }
                            break;
                        }
                    }
                }
                // Pieces of an earlier call's reply whose last ack was lost.
                Packet::Data { count, .. } => stale(&self.socket, from, h, count)?,
                Packet::Status { status, .. } if from == self.server && h == header => {
                    heard = now;
                    match status {
                        // The call arrived and is running: the worker missed nothing.
                        STATUS_IN_PROGRESS => accepted = true,
                        STATUS_ERROR => return Err(RpcError::Rejected),
                        _ => {} // READY: the worker is still waiting for pieces; keep sending
                    }
                }
                _ => {}
            }
        }

        // The reply is a status byte, then the packed results, as over TCP.
        let reply = inc.into_body();
        let Some((&status, results)) = reply.split_first() else {
            return Err(RpcError::BadReply);
        };
        match status {
            STATUS_OK => unpack(results).ok_or(RpcError::BadReply),
            STATUS_FAILED => Err(RpcError::Failed),
            _ => Err(RpcError::Rejected),
        }
    }
}

// The stale DATA rule: pieces of a message this side isn't receiving get "you're done".
fn stale(socket: &UdpSocket, to: SocketAddr, header: Header, count: u32) -> io::Result<()> {
    udp::send_packet(socket, to, header, &Packet::Ack(Ack::stale(count)))
}
