// The UDP transport: packets, and messages cut into pieces with a window and acks.
// See udp_design.md (sections 3-5) for the format and the rules this file follows.
//
// What's here:
//   - Header, Packet, encode(), decode(): the bytes of one datagram.
//   - send_packet(), recv_packet(): one datagram out or in.
//   - Outgoing, Incoming: one message being sent or received. They do no I/O: they say which
//     pieces to send and when to ack, so they can be tested without a network.
//   - send_message(), recv_message(): blocking loops for a worker, which talks to one peer
//     about one request at a time. The client drives Outgoing and Incoming itself, because
//     it also has to heartbeat while it waits.
// It knows nothing about the RPC protocol beyond the header.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 12;
// Data bytes per DATA packet. With the headers a datagram is at most 1,448 bytes on the wire,
// under the 1,500-byte MTU, so the network never has to fragment it.
pub const PIECE: usize = 1400;
pub const MAX_DATAGRAM: usize = HEADER_LEN + 8 + PIECE;
// Pieces a sender may have out past the receiver's `next`. 32 datagrams fit the default 208 KB
// receive buffer even at 4 KB each (udp_design.md section 5).
pub const WINDOW: u16 = 32;
// The receiver acks at least this often.
pub const ACK_EVERY: u32 = 8;
// Resend timeout: starts at RESEND, doubles each time it fires with no progress, up to MAX_RESEND.
pub const RESEND: Duration = Duration::from_millis(5);
pub const MAX_RESEND: Duration = Duration::from_millis(100);
// A peer that makes no progress for this long is given up on.
pub const GIVE_UP: Duration = Duration::from_secs(2);
// The largest message, as for TCP, so a bad count can't make the receiver allocate gigabytes.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const MAX_PIECES: u32 = (MAX_MESSAGE / PIECE + 1) as u32;

// Packet kinds (the second header byte).
const REQUEST_ID: u8 = 1;
const ID: u8 = 2;
const HEARTBEAT: u8 = 3;
const STATUS: u8 = 4;
const READY: u8 = 5;
const DATA: u8 = 6;
const ACK: u8 = 7;

// Who a packet is about: the client that sent the request, and the request ID (-1 = none yet).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Header {
    pub client: u32,
    pub id: i32,
}

// What a receiver has: every piece below `next`, plus the pieces the bitmap shows
// (bit i = piece next + 1 + i). `window`: how many pieces from `next` on the sender may have out.
// `count`: the number of pieces in the message, echoed so a sender can tell which message it's for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ack {
    pub next: u32,
    pub bitmap: u64,
    pub window: u16,
    pub count: u32,
}

impl Ack {
    // The answer to a DATA packet for a message the receiver isn't receiving (an old one, or one
    // it already has): "you're done". Built from the packet alone (the stale DATA rule).
    pub fn stale(count: u32) -> Ack {
        Ack {
            next: count,
            bitmap: 0,
            window: WINDOW,
            count,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Packet<'a> {
    RequestId {
        counter: u32,
    },
    Id {
        counter: u32,
    },
    Heartbeat,
    Status {
        status: u8,
        port: u16,
    },
    Ready {
        counter: u32,
        port: u16,
    },
    // bytes borrows the buffer the datagram was received into.
    Data {
        piece: u32,
        count: u32,
        bytes: &'a [u8],
    },
    Ack(Ack),
}

// ---- Bytes ----

// Writes one datagram into out (cleared first).
pub fn encode(header: Header, packet: &Packet, out: &mut Vec<u8>) {
    let kind = match packet {
        Packet::RequestId { .. } => REQUEST_ID,
        Packet::Id { .. } => ID,
        Packet::Heartbeat => HEARTBEAT,
        Packet::Status { .. } => STATUS,
        Packet::Ready { .. } => READY,
        Packet::Data { .. } => DATA,
        Packet::Ack(_) => ACK,
    };
    out.clear();
    out.extend_from_slice(&[VERSION, kind, 0, 0]);
    out.extend_from_slice(&header.client.to_be_bytes());
    out.extend_from_slice(&header.id.to_be_bytes());
    match *packet {
        Packet::RequestId { counter } | Packet::Id { counter } => {
            out.extend_from_slice(&counter.to_be_bytes())
        }
        Packet::Heartbeat => {}
        Packet::Status { status, port } => {
            out.push(status);
            out.extend_from_slice(&port.to_be_bytes());
        }
        Packet::Ready { counter, port } => {
            out.extend_from_slice(&counter.to_be_bytes());
            out.extend_from_slice(&port.to_be_bytes());
        }
        Packet::Data {
            piece,
            count,
            bytes,
        } => {
            out.extend_from_slice(&piece.to_be_bytes());
            out.extend_from_slice(&count.to_be_bytes());
            out.extend_from_slice(bytes);
        }
        Packet::Ack(ack) => {
            out.extend_from_slice(&ack.next.to_be_bytes());
            out.extend_from_slice(&ack.bitmap.to_be_bytes());
            out.extend_from_slice(&ack.window.to_be_bytes());
            out.extend_from_slice(&ack.count.to_be_bytes());
        }
    }
}

// Reads one datagram. None for anything malformed: wrong version, unknown kind, wrong length.
pub fn decode(datagram: &[u8]) -> Option<(Header, Packet<'_>)> {
    let (head, body) = datagram.split_at_checked(HEADER_LEN)?;
    if head[0] != VERSION {
        return None;
    }
    let header = Header {
        client: u32::from_be_bytes(head[4..8].try_into().ok()?),
        id: i32::from_be_bytes(head[8..12].try_into().ok()?),
    };
    let u16_at = |i: usize| Some(u16::from_be_bytes(body.get(i..i + 2)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_be_bytes(body.get(i..i + 4)?.try_into().ok()?));
    let u64_at = |i: usize| Some(u64::from_be_bytes(body.get(i..i + 8)?.try_into().ok()?));
    // Fixed-size kinds must be exactly their size.
    let exact = |len: usize| (body.len() == len).then_some(());
    let packet = match head[1] {
        REQUEST_ID => {
            exact(4)?;
            Packet::RequestId {
                counter: u32_at(0)?,
            }
        }
        ID => {
            exact(4)?;
            Packet::Id {
                counter: u32_at(0)?,
            }
        }
        HEARTBEAT => {
            exact(0)?;
            Packet::Heartbeat
        }
        STATUS => {
            exact(3)?;
            Packet::Status {
                status: body[0],
                port: u16_at(1)?,
            }
        }
        READY => {
            exact(6)?;
            Packet::Ready {
                counter: u32_at(0)?,
                port: u16_at(4)?,
            }
        }
        DATA => {
            let bytes = body.get(8..)?;
            if bytes.len() > PIECE {
                return None;
            }
            Packet::Data {
                piece: u32_at(0)?,
                count: u32_at(4)?,
                bytes,
            }
        }
        ACK => {
            exact(18)?;
            Packet::Ack(Ack {
                next: u32_at(0)?,
                bitmap: u64_at(4)?,
                window: u16_at(12)?,
                count: u32_at(14)?,
            })
        }
        _ => return None,
    };
    Some((header, packet))
}

// ---- One datagram ----

// RCP_UDP_DROP=0.05 drops 5% of the packets this process sends, to test recovery from loss.
fn drop_rate() -> f64 {
    static RATE: OnceLock<f64> = OnceLock::new();
    *RATE.get_or_init(|| {
        let rate = std::env::var("RCP_UDP_DROP")
            .ok()
            .and_then(|v| v.parse::<f64>().ok());
        match rate {
            Some(r) if r > 0.0 => {
                eprintln!(
                    "RCP_UDP_DROP: dropping {:.1}% of sent UDP packets",
                    r * 100.0
                );
                r.min(1.0)
            }
            _ => 0.0,
        }
    })
}

pub fn send_packet(
    socket: &UdpSocket,
    to: SocketAddr,
    header: Header,
    packet: &Packet,
) -> io::Result<()> {
    let rate = drop_rate();
    if rate > 0.0 && rand::random::<f64>() < rate {
        return Ok(());
    }
    let mut out = Vec::with_capacity(MAX_DATAGRAM);
    encode(header, packet, &mut out);
    socket.send_to(&out, to)?;
    Ok(())
}

// Waits up to timeout for one well-formed datagram, skipping malformed ones.
// Ok(None) means the time ran out. buf should hold MAX_DATAGRAM + 1 bytes, so a datagram that is
// too big shows up as too big instead of being cut to fit.
pub fn recv_packet<'a>(
    socket: &UdpSocket,
    buf: &'a mut [u8],
    timeout: Duration,
) -> io::Result<Option<(SocketAddr, Header, Packet<'a>)>> {
    let deadline = Instant::now() + timeout;
    let (len, from) = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        // A read timeout of zero is refused, so wait at least a few microseconds.
        socket.set_read_timeout(Some(left.max(Duration::from_micros(10))))?;
        match socket.recv_from(buf) {
            Ok((len, from)) if len <= MAX_DATAGRAM && decode(&buf[..len]).is_some() => {
                break (len, from);
            }
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    };
    // Decoded once more outside the loop: the borrow checker can't see that buf is free again
    // after a datagram is skipped. It's a few dozen byte reads.
    let (header, packet) = decode(&buf[..len]).expect("decoded above");
    Ok(Some((from, header, packet)))
}

// ---- One message going out ----

pub struct Outgoing {
    body: Vec<u8>,
    count: u32,
    // Every piece below next has been acked.
    next: u32,
    // Pieces acked so far (below next, or shown in a bitmap).
    acked: Vec<bool>,
    // Pieces below sent have gone out at least once.
    sent: u32,
    window: u16,
    // Pieces an ack showed missing, to resend at once. Each piece is fast-resent at most once.
    fast: Vec<u32>,
    fast_done: Vec<bool>,
    // When the resend timer fires, and how long it waits next time.
    timer: Instant,
    backoff: Duration,
    // The last time an ack showed something new.
    progress: Instant,
}

impl Outgoing {
    pub fn new(body: Vec<u8>, now: Instant) -> Outgoing {
        // An empty message is still one piece, of 0 bytes, so the receiver learns it.
        let count = body.len().div_ceil(PIECE).max(1) as u32;
        Outgoing {
            body,
            count,
            next: 0,
            acked: vec![false; count as usize],
            sent: 0,
            window: WINDOW,
            fast: Vec::new(),
            fast_done: vec![false; count as usize],
            timer: now + RESEND,
            backoff: RESEND,
            progress: now,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // only the tests ask
    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn done(&self) -> bool {
        self.next >= self.count
    }

    // When the resend timer fires: wait for an ack until then.
    pub fn timer(&self) -> Instant {
        self.timer
    }

    // How long since an ack last showed progress.
    pub fn idle(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.progress)
    }

    // The pieces to send now: fast resends, then everything unacked if the timer fired,
    // then new pieces while the window has room.
    pub fn due(&mut self, now: Instant) -> Vec<u32> {
        let mut list: Vec<u32> = std::mem::take(&mut self.fast);
        list.retain(|&p| !self.acked[p as usize]);
        if self.done() {
            return Vec::new();
        }
        if now >= self.timer {
            let end = self.sent.min(self.window_end());
            for p in self.next..end {
                if !self.acked[p as usize] && !list.contains(&p) {
                    list.push(p);
                }
            }
            self.backoff = (self.backoff * 2).min(MAX_RESEND);
            self.timer = now + self.backoff;
        }
        while self.sent < self.window_end() {
            list.push(self.sent);
            self.sent += 1;
        }
        list
    }

    // Piece i as a DATA packet.
    pub fn piece(&self, i: u32) -> Packet<'_> {
        let start = i as usize * PIECE;
        let end = (start + PIECE).min(self.body.len());
        Packet::Data {
            piece: i,
            count: self.count,
            bytes: &self.body[start.min(end)..end],
        }
    }

    pub fn on_ack(&mut self, ack: Ack, now: Instant) {
        if ack.count != self.count {
            return; // for some other message
        }
        let mut news = false;
        let ack_next = ack.next.min(self.count);
        if ack_next > self.next {
            for p in self.next..ack_next {
                self.acked[p as usize] = true;
            }
            self.next = ack_next;
            news = true;
            // The cumulative ack moved: the timer starts over.
            self.backoff = RESEND;
            self.timer = now + RESEND;
        }
        let mut highest = None;
        for i in 0..64 {
            if ack.bitmap & (1 << i) == 0 {
                continue;
            }
            let p = ack_next as u64 + 1 + i;
            if p >= self.count as u64 {
                break;
            }
            highest = Some(p as u32);
            if !self.acked[p as usize] {
                self.acked[p as usize] = true;
                news = true;
            }
        }
        if news {
            self.progress = now;
        }
        self.window = ack.window.max(1);
        // Fast resend: pieces below the highest one the receiver has are missing, not slow.
        if let Some(highest) = highest {
            for p in self.next..highest {
                let i = p as usize;
                if p < self.sent && !self.acked[i] && !self.fast_done[i] {
                    self.fast_done[i] = true;
                    self.fast.push(p);
                }
            }
        }
    }

    fn window_end(&self) -> u32 {
        self.next.saturating_add(self.window as u32).min(self.count)
    }
}

// ---- One message coming in ----

pub struct Incoming {
    // Known from the first piece; 0 until then.
    count: u32,
    body: Vec<u8>,
    have: Vec<bool>,
    // Every piece below next has arrived.
    next: u32,
    // The length of the last piece, once it has arrived.
    last_len: usize,
    // Pieces taken since the last ack was built.
    unacked: u32,
    // An ack has already reported the current gap (so the next out-of-order piece doesn't
    // trigger another one).
    gap_reported: bool,
}

impl Default for Incoming {
    fn default() -> Self {
        Incoming::new()
    }
}

impl Incoming {
    pub fn new() -> Incoming {
        Incoming {
            count: 0,
            body: Vec::new(),
            have: Vec::new(),
            next: 0,
            last_len: 0,
            unacked: 0,
            gap_reported: false,
        }
    }

    // True once any piece has arrived.
    pub fn started(&self) -> bool {
        self.count > 0
    }

    pub fn done(&self) -> bool {
        self.count > 0 && self.next >= self.count
    }

    // Takes one piece. Returns true when an ack should go out now: the message is complete,
    // the piece arrived twice (the sender is resending, so an ack was probably lost), a new gap
    // appeared, or ACK_EVERY pieces have come in since the last ack.
    // Pieces that don't fit (wrong count, wrong length, out of range) are ignored.
    pub fn on_data(&mut self, piece: u32, count: u32, bytes: &[u8]) -> bool {
        if count == 0 || count > MAX_PIECES || piece >= count {
            return false;
        }
        if self.count == 0 {
            self.count = count;
            self.body = vec![0; count as usize * PIECE];
            self.have = vec![false; count as usize];
        } else if count != self.count {
            return false;
        }
        let last = piece == count - 1;
        if bytes.len() > PIECE || (!last && bytes.len() != PIECE) {
            return false;
        }
        let i = piece as usize;
        if self.have[i] {
            return true;
        }
        self.have[i] = true;
        self.body[i * PIECE..i * PIECE + bytes.len()].copy_from_slice(bytes);
        if last {
            self.last_len = bytes.len();
        }
        self.unacked += 1;

        let in_order = piece == self.next;
        while self.next < self.count && self.have[self.next as usize] {
            self.next += 1;
        }
        if in_order && !self.has_gap() {
            self.gap_reported = false;
        }
        self.done() || (!in_order && !self.gap_reported) || self.unacked >= ACK_EVERY
    }

    // The ack to send for what has arrived so far.
    pub fn ack(&mut self) -> Ack {
        self.unacked = 0;
        if self.has_gap() {
            self.gap_reported = true;
        }
        let mut bitmap = 0u64;
        for i in 0..64u32 {
            let p = self.next as u64 + 1 + i as u64;
            if p >= self.count as u64 {
                break;
            }
            if self.have[p as usize] {
                bitmap |= 1 << i;
            }
        }
        Ack {
            next: self.next,
            bitmap,
            window: WINDOW,
            count: self.count,
        }
    }

    // The whole message. Only meaningful once done().
    pub fn into_body(mut self) -> Vec<u8> {
        self.body
            .truncate((self.count as usize - 1) * PIECE + self.last_len);
        self.body
    }

    // Some piece past next has arrived (so next is waiting on a missing one).
    fn has_gap(&self) -> bool {
        self.have[self.next as usize..].iter().any(|&h| h)
    }
}

// ---- Whole messages, for a worker ----

// Sends body to peer and waits until all of it is acked.
// all_sent is called once, when the last piece has gone out for the first time (for tracing).
// Fails with TimedOut if the peer makes no progress for GIVE_UP.
// DATA arriving meanwhile is for a message this side isn't receiving, so it gets the stale ack.
pub fn send_message(
    socket: &UdpSocket,
    peer: SocketAddr,
    header: Header,
    body: Vec<u8>,
    mut all_sent: impl FnMut(),
) -> io::Result<()> {
    let mut out = Outgoing::new(body, Instant::now());
    let last = out.count - 1;
    let mut last_sent = false;
    let mut buf = vec![0u8; MAX_DATAGRAM + 1];
    loop {
        let now = Instant::now();
        for p in out.due(now) {
            send_packet(socket, peer, header, &out.piece(p))?;
            if p == last && !last_sent {
                last_sent = true;
                all_sent();
            }
        }
        if out.done() {
            return Ok(());
        }
        if out.idle(now) > GIVE_UP {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "peer stopped acking",
            ));
        }
        let wait = out.timer().saturating_duration_since(now);
        match recv_packet(socket, &mut buf, wait)? {
            Some((from, h, Packet::Ack(ack))) if from == peer && h == header => {
                out.on_ack(ack, Instant::now())
            }
            Some((from, h, Packet::Data { count, .. })) => {
                send_packet(socket, from, h, &Packet::Ack(Ack::stale(count)))?
            }
            _ => {}
        }
    }
}

// Receives one message from peer about header, acking as it goes, and returns it.
// Fails with TimedOut if no piece arrives within first_wait, or if pieces stop for GIVE_UP.
// DATA for any other message gets the stale ack.
pub fn recv_message(
    socket: &UdpSocket,
    peer: SocketAddr,
    header: Header,
    first_wait: Duration,
) -> io::Result<Vec<u8>> {
    let mut inc = Incoming::new();
    let mut buf = vec![0u8; MAX_DATAGRAM + 1];
    let start = Instant::now();
    let mut progress = start;
    loop {
        let now = Instant::now();
        if !inc.started() && now - start > first_wait {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no data arrived"));
        }
        if inc.started() && now - progress > GIVE_UP {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "peer stopped sending",
            ));
        }
        let wait = if inc.started() {
            RESEND
        } else {
            first_wait.saturating_sub(now - start)
        };
        match recv_packet(socket, &mut buf, wait)? {
            Some((
                from,
                h,
                Packet::Data {
                    piece,
                    count,
                    bytes,
                },
            )) if from == peer && h == header => {
                progress = Instant::now();
                if inc.on_data(piece, count, bytes) {
                    send_packet(socket, peer, header, &Packet::Ack(inc.ack()))?;
                }
                if inc.done() {
                    return Ok(inc.into_body());
                }
            }
            Some((from, h, Packet::Data { count, .. })) => {
                send_packet(socket, from, h, &Packet::Ack(Ack::stale(count)))?
            }
            Some(_) => {}
            // Quiet for RESEND mid-message: re-ack, in case the last ack was lost.
            None if inc.started() => send_packet(socket, peer, header, &Packet::Ack(inc.ack()))?,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    const H: Header = Header {
        client: 0x5A3C,
        id: 1042,
    };

    fn message(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    fn roundtrip(packet: Packet) {
        let mut out = Vec::new();
        encode(H, &packet, &mut out);
        assert!(out.len() <= MAX_DATAGRAM);
        assert_eq!(decode(&out), Some((H, packet)));
    }

    #[test]
    fn every_kind_survives_encode_and_decode() {
        roundtrip(Packet::RequestId { counter: 17 });
        roundtrip(Packet::Id { counter: 17 });
        roundtrip(Packet::Heartbeat);
        roundtrip(Packet::Status {
            status: 6,
            port: 8088,
        });
        roundtrip(Packet::Ready {
            counter: 17,
            port: 8088,
        });
        roundtrip(Packet::Data {
            piece: 3,
            count: 4,
            bytes: &[1, 2, 3],
        });
        roundtrip(Packet::Data {
            piece: 0,
            count: 1,
            bytes: &[],
        });
        roundtrip(Packet::Data {
            piece: 0,
            count: 2,
            bytes: &[9; PIECE],
        });
        roundtrip(Packet::Ack(Ack {
            next: 5,
            bitmap: 0b1011,
            window: WINDOW,
            count: 40,
        }));
        let minus_one = Header { client: 1, id: -1 };
        let mut out = Vec::new();
        encode(minus_one, &Packet::Heartbeat, &mut out);
        assert_eq!(decode(&out), Some((minus_one, Packet::Heartbeat)));
    }

    #[test]
    fn malformed_datagrams_are_rejected() {
        let mut out = Vec::new();
        encode(H, &Packet::Id { counter: 1 }, &mut out);
        assert!(decode(&out[..out.len() - 1]).is_none(), "too short");
        let mut longer = out.clone();
        longer.push(0);
        assert!(decode(&longer).is_none(), "too long for a fixed-size kind");
        let mut version = out.clone();
        version[0] = 2;
        assert!(decode(&version).is_none(), "wrong version");
        let mut kind = out.clone();
        kind[1] = 99;
        assert!(decode(&kind).is_none(), "unknown kind");
        assert!(decode(&[]).is_none());
        encode(
            H,
            &Packet::Data {
                piece: 0,
                count: 1,
                bytes: &[0; PIECE],
            },
            &mut out,
        );
        out.push(0);
        assert!(decode(&out).is_none(), "piece bigger than PIECE");
    }

    #[test]
    fn a_message_without_loss() {
        let now = Instant::now();
        let body = message(5 * PIECE + 123);
        let mut out = Outgoing::new(body.clone(), now);
        assert_eq!(out.count(), 6);
        let mut inc = Incoming::new();
        let due = out.due(now);
        assert_eq!(due, vec![0, 1, 2, 3, 4, 5], "all six fit the window");
        for p in due {
            let Packet::Data {
                piece,
                count,
                bytes,
            } = out.piece(p)
            else {
                panic!()
            };
            if inc.on_data(piece, count, bytes) {
                out.on_ack(inc.ack(), now);
            }
        }
        assert!(inc.done() && out.done());
        assert_eq!(inc.into_body(), body);
    }

    #[test]
    fn empty_and_exact_multiple_messages() {
        for len in [0, PIECE, 3 * PIECE] {
            let now = Instant::now();
            let body = message(len);
            let mut out = Outgoing::new(body.clone(), now);
            let mut inc = Incoming::new();
            for p in out.due(now) {
                let Packet::Data {
                    piece,
                    count,
                    bytes,
                } = out.piece(p)
                else {
                    panic!()
                };
                if inc.on_data(piece, count, bytes) {
                    out.on_ack(inc.ack(), now);
                }
            }
            assert!(out.done(), "len {len}");
            assert_eq!(inc.into_body(), body, "len {len}");
        }
    }

    #[test]
    fn the_window_limits_pieces_in_flight() {
        let now = Instant::now();
        let mut out = Outgoing::new(message(100 * PIECE), now);
        assert_eq!(out.due(now).len(), WINDOW as usize);
        assert!(out.due(now).is_empty(), "nothing new until an ack");
        // An ack through piece 8 frees 8 places.
        out.on_ack(
            Ack {
                next: 8,
                bitmap: 0,
                window: WINDOW,
                count: 100,
            },
            now,
        );
        assert_eq!(out.due(now), (32..40).collect::<Vec<u32>>());
    }

    #[test]
    fn an_ack_showing_a_gap_resends_it_at_once_but_only_once() {
        let now = Instant::now();
        let mut out = Outgoing::new(message(4 * PIECE), now);
        out.due(now);
        // Piece 1 lost: the receiver has 0, 2 and 3.
        let ack = Ack {
            next: 1,
            bitmap: 0b11,
            window: WINDOW,
            count: 4,
        };
        out.on_ack(ack, now);
        assert_eq!(out.due(now), vec![1]);
        out.on_ack(ack, now);
        assert!(
            out.due(now).is_empty(),
            "fast resend happens once per piece"
        );
        // If that copy is lost too, the timer covers it.
        assert_eq!(out.due(now + RESEND), vec![1]);
    }

    #[test]
    fn the_resend_timer_backs_off_and_resets_on_progress() {
        let start = Instant::now();
        let mut out = Outgoing::new(message(3 * PIECE), start);
        out.due(start);
        let t1 = start + RESEND;
        assert_eq!(out.due(t1), vec![0, 1, 2]);
        assert_eq!(out.timer(), t1 + 2 * RESEND, "doubled");
        let t2 = out.timer();
        assert_eq!(out.due(t2), vec![0, 1, 2]);
        assert_eq!(out.timer(), t2 + 4 * RESEND);
        out.on_ack(
            Ack {
                next: 1,
                bitmap: 0,
                window: WINDOW,
                count: 3,
            },
            t2,
        );
        assert_eq!(out.timer(), t2 + RESEND, "progress resets it");
        assert_eq!(out.idle(t2), Duration::ZERO);
    }

    #[test]
    fn acks_for_another_message_are_ignored() {
        let now = Instant::now();
        let mut out = Outgoing::new(message(3 * PIECE), now);
        out.due(now);
        out.on_ack(Ack::stale(7), now);
        assert!(!out.done());
        out.on_ack(Ack::stale(3), now);
        assert!(out.done(), "the stale ack for this message means done");
    }

    #[test]
    fn the_receiver_acks_gaps_duplicates_and_every_eighth_piece() {
        let mut inc = Incoming::new();
        let piece = [0u8; PIECE];
        assert!(!inc.on_data(0, 40, &piece));
        assert!(inc.on_data(2, 40, &piece), "a new gap: ack at once");
        let ack = inc.ack();
        assert_eq!((ack.next, ack.bitmap), (1, 0b1));
        assert!(!inc.on_data(3, 40, &piece), "same gap, already reported");
        assert!(inc.on_data(3, 40, &piece), "a duplicate: ack");
        inc.ack();
        assert!(!inc.on_data(1, 40, &piece), "fills the gap");
        assert_eq!(inc.ack().next, 4);
        for p in 4..11 {
            assert!(!inc.on_data(p, 40, &piece), "piece {p}");
        }
        assert!(inc.on_data(11, 40, &piece), "the eighth since the last ack");
    }

    #[test]
    fn pieces_that_dont_fit_are_ignored() {
        let mut inc = Incoming::new();
        assert!(!inc.on_data(0, 0, &[]), "count 0");
        assert!(!inc.on_data(5, 5, &[]), "piece past the end");
        assert!(
            !inc.on_data(0, MAX_PIECES + 1, &[0; PIECE]),
            "too big a message"
        );
        assert!(!inc.started());
        assert!(
            !inc.on_data(0, 3, &[0; 10]),
            "a short piece that isn't the last"
        );
        inc.on_data(1, 3, &[0; PIECE]);
        assert!(
            !inc.on_data(0, 4, &[0; PIECE]),
            "another count than the first piece's"
        );
        assert_eq!(inc.ack().count, 3);
    }

    // Both directions lose packets at random; the message must still arrive whole, and the
    // sender must learn it did. Time is simulated, so this runs in milliseconds.
    #[test]
    fn a_message_arrives_whole_over_a_lossy_network() {
        for (seed, loss) in [(1, 0.05), (2, 0.2), (3, 0.4), (4, 0.2)] {
            let mut rng = StdRng::seed_from_u64(seed);
            let body = message(300 * PIECE + 77);
            let start = Instant::now();
            let mut now = start;
            let mut out = Outgoing::new(body.clone(), now);
            let mut inc = Incoming::new();
            let mut quiet_since = now;
            while !(out.done() && inc.done()) {
                assert!(now - start < Duration::from_secs(120), "seed {seed}: stuck");
                for p in out.due(now) {
                    if rng.random::<f64>() < loss {
                        continue;
                    }
                    let Packet::Data {
                        piece,
                        count,
                        bytes,
                    } = out.piece(p)
                    else {
                        panic!()
                    };
                    quiet_since = now;
                    // A piece for a finished message gets the stale ack, as a worker would send.
                    let ack = if inc.done() {
                        Some(Ack::stale(count))
                    } else {
                        inc.on_data(piece, count, bytes).then(|| inc.ack())
                    };
                    if let Some(ack) = ack.filter(|_| rng.random::<f64>() >= loss) {
                        out.on_ack(ack, now);
                    }
                }
                // recv_message's re-ack when the pieces stop for RESEND.
                if inc.started() && !inc.done() && now - quiet_since >= RESEND {
                    quiet_since = now;
                    let ack = inc.ack();
                    if rng.random::<f64>() >= loss {
                        out.on_ack(ack, now);
                    }
                }
                now += Duration::from_micros(150);
            }
            assert_eq!(inc.into_body(), body, "seed {seed}");
        }
    }

    // The worker helpers over real sockets on localhost: a 100 KB message one way, a reply back.
    #[test]
    fn send_and_receive_over_localhost() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let call = message(100 * 1024);
        let reply = message(3000);
        let expected_call = call.clone();
        let expected_reply = reply.clone();
        let worker = std::thread::spawn(move || {
            let got = recv_message(&b, a_addr, H, Duration::from_secs(5)).unwrap();
            assert_eq!(got, expected_call);
            send_message(&b, a_addr, H, reply, || {}).unwrap();
        });
        let mut all_sent = false;
        send_message(&a, b_addr, H, call, || all_sent = true).unwrap();
        assert!(all_sent, "the all_sent hook ran");
        let got = recv_message(&a, b_addr, H, Duration::from_secs(5)).unwrap();
        assert_eq!(got, expected_reply);
        worker.join().unwrap();
    }

    #[test]
    fn recv_message_gives_up_when_nothing_comes() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let nobody: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let err = recv_message(&a, nobody, H, Duration::from_millis(30)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
