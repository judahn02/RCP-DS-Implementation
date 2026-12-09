// The tcp2 transport (tcp2_design.md): one TCP connection per bridge, kept open.
// Every message, both directions, is a frame:
//
//   id i32 | length u32 | body (length bytes)          big-endian, 8-byte header
//
// Right after accepting, the server sends a hello: a frame with id 0 and the body
// "RCP2" + base u32, where base is the first request ID this connection should use.
//
// This file only knows frames. Which thread reads or writes them is up to the front ends.

use std::io::{self, IoSlice, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

// Frame bodies longer than this are rejected, so a bad length can't make the reader allocate
// huge buffers.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;

// How long the bridge waits for the hello after connecting.
pub const HELLO_WAIT: Duration = Duration::from_secs(10);

const HEADER_LEN: usize = 8;
const MAGIC: &[u8; 4] = b"RCP2";

// Each connection gets its own block of IDs, so IDs stay unique across bridges and reconnects
// within one server run (the trace report matches bridge and server records by ID).
const ID_BLOCK: i32 = 1 << 24;
// Blocks 1..=127 fit in a positive i32. Block 0 is skipped, so no ID is 0 (the hello's id).
const ID_BLOCKS: u32 = (i32::MAX / ID_BLOCK) as u32;

// The first ID of connection number conn (1, 2, 3, ...): conn * 2^24. After 127 connections it
// wraps around to block 1, so IDs could then repeat; that only matters for tracing.
pub fn id_base(conn: u32) -> i32 {
    let block = (conn.max(1) - 1) % ID_BLOCKS + 1;
    block as i32 * ID_BLOCK
}

// Sends one frame. The header and body go out together in one writev, without copying the body,
// so with TCP_NODELAY a small frame is one segment.
pub fn send_frame(stream: &mut impl Write, id: i32, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message too large",
        ));
    }
    let mut header = [0u8; HEADER_LEN];
    header[..4].copy_from_slice(&id.to_be_bytes());
    header[4..].copy_from_slice(&(body.len() as u32).to_be_bytes());
    write_all_vectored(stream, &mut [IoSlice::new(&header), IoSlice::new(body)])
}

// Reads one frame. None means the other side closed the connection between frames;
// closing in the middle of a frame is an error.
pub fn recv_frame(stream: &mut impl Read) -> io::Result<Option<(i32, Vec<u8>)>> {
    let mut header = [0u8; HEADER_LEN];
    if !read_header(stream, &mut header)? {
        return Ok(None);
    }
    let id = i32::from_be_bytes(header[..4].try_into().unwrap());
    let len = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
    if len > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(Some((id, body)))
}

// Sends the hello: this connection's first request ID.
pub fn send_hello(stream: &mut impl Write, base: i32) -> io::Result<()> {
    let mut body = [0u8; 8];
    body[..4].copy_from_slice(MAGIC);
    body[4..].copy_from_slice(&(base as u32).to_be_bytes());
    send_frame(stream, 0, &body)
}

// Waits up to wait (HELLO_WAIT) for the server's hello and returns the first request ID to use.
// Leaves the stream's read timeout at wait; the caller sets the one it needs next.
// A server built without tcp2 accepts the connection but never sends a hello, so a missing or
// wrong hello is reported as that.
pub fn recv_hello(stream: &mut TcpStream, wait: Duration) -> io::Result<i32> {
    stream.set_read_timeout(Some(wait))?;
    let not_tcp2 = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{what} from the server: is it built with TRANSPORT=tcp2?"),
        )
    };
    let frame = match recv_frame(stream) {
        Ok(frame) => frame,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            return Err(not_tcp2("no hello"));
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(not_tcp2("a bad hello")),
        Err(e) => return Err(e),
    };
    let Some((0, body)) = frame else {
        return Err(not_tcp2("no hello"));
    };
    if body.len() != 8 || &body[..4] != MAGIC {
        return Err(not_tcp2("a bad hello"));
    }
    let base = u32::from_be_bytes(body[4..].try_into().unwrap());
    i32::try_from(base).map_err(|_| not_tcp2("a bad hello"))
}

// Fills header. Returns false if the stream ended before its first byte (a clean close).
fn read_header(stream: &mut impl Read, header: &mut [u8; HEADER_LEN]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < HEADER_LEN {
        match stream.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

// Write::write_all_vectored isn't stable yet, so this is the same loop: writev until every
// slice is out, skipping past what each call wrote.
fn write_all_vectored(stream: &mut impl Write, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    while !bufs.is_empty() {
        match stream.write_vectored(bufs) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::thread;

    fn message(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    // Two connected streams over localhost.
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn frames_survive_back_to_back_then_a_clean_close() {
        let mut wire = Vec::new();
        let bodies = [message(0), message(1), message(1400), message(70_000)];
        for (i, body) in bodies.iter().enumerate() {
            send_frame(&mut wire, i as i32 - 1, body).unwrap();
        }
        assert_eq!(
            wire.len(),
            bodies.iter().map(|b| HEADER_LEN + b.len()).sum::<usize>()
        );

        let mut r = Cursor::new(wire);
        for (i, body) in bodies.iter().enumerate() {
            let (id, got) = recv_frame(&mut r).unwrap().expect("a frame");
            assert_eq!(id, i as i32 - 1);
            assert_eq!(&got, body);
        }
        assert!(
            recv_frame(&mut r).unwrap().is_none(),
            "EOF between frames is a clean close"
        );
    }

    #[test]
    fn closing_inside_a_frame_is_an_error() {
        let mut wire = Vec::new();
        send_frame(&mut wire, 5, &message(100)).unwrap();
        for cut in [3, HEADER_LEN, HEADER_LEN + 50] {
            let err = recv_frame(&mut Cursor::new(&wire[..cut])).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn oversized_lengths_are_refused_both_ways() {
        // A header claiming a body over the limit: refused before allocating anything.
        let mut wire = 7i32.to_be_bytes().to_vec();
        wire.extend_from_slice(&(MAX_MESSAGE as u32 + 1).to_be_bytes());
        let err = recv_frame(&mut Cursor::new(wire)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // MAX_MESSAGE itself is fine (its length is checked, not sent here); one more is not.
        let big = vec![0u8; MAX_MESSAGE + 1];
        let err = send_frame(&mut Vec::new(), 1, &big).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn big_frames_cross_a_real_socket_both_ways() {
        // 3 MiB is more than the socket buffers hold, so both ends wait on each other mid-frame.
        // (A blocking socket still takes it in one writev; partial writes are tested below.)
        let (mut client, mut server) = pair();
        let call = message(3 << 20);
        let expected = call.clone();
        let echo = thread::spawn(move || {
            let (id, body) = recv_frame(&mut server).unwrap().unwrap();
            assert_eq!(body, expected);
            send_frame(&mut server, id, &body[..1 << 20]).unwrap();
            // Then close: the client sees a clean EOF after the reply.
        });
        send_frame(&mut client, 42, &call).unwrap();
        let (id, reply) = recv_frame(&mut client).unwrap().unwrap();
        assert_eq!(id, 42);
        assert_eq!(reply, call[..1 << 20]);
        echo.join().unwrap();
        assert!(recv_frame(&mut client).unwrap().is_none());
    }

    // A writer that takes at most a few bytes per call and is sometimes interrupted, like a socket
    // with a write timeout (WRITE_TIMEOUT), which can return after writing only part of a frame.
    struct Chunky {
        out: Vec<u8>,
        calls: usize,
    }

    impl Write for Chunky {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls % 5 == 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(3 + self.calls % 1000);
            self.out.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_writes_are_picked_up_where_they_stopped() {
        let mut w = Chunky {
            out: Vec::new(),
            calls: 0,
        };
        let bodies = [message(100_000), message(0), message(5)];
        for (i, body) in bodies.iter().enumerate() {
            send_frame(&mut w, i as i32, body).unwrap();
        }
        assert!(
            w.calls > 100,
            "the writer really was called in small pieces"
        );
        let mut r = Cursor::new(w.out);
        for (i, body) in bodies.iter().enumerate() {
            assert_eq!(
                recv_frame(&mut r).unwrap().unwrap(),
                (i as i32, body.clone())
            );
        }
        assert!(recv_frame(&mut r).unwrap().is_none());
    }

    #[test]
    fn hello_gives_the_base() {
        let (mut client, mut server) = pair();
        send_hello(&mut server, id_base(3)).unwrap();
        assert_eq!(recv_hello(&mut client, HELLO_WAIT).unwrap(), 3 << 24);
        // A call frame sent after the hello still reads normally.
        send_frame(&mut server, 9, b"after").unwrap();
        assert_eq!(
            recv_frame(&mut client).unwrap().unwrap(),
            (9, b"after".to_vec())
        );
    }

    #[test]
    fn a_server_without_tcp2_is_named_in_the_error() {
        let wait = Duration::from_millis(100);
        let says_tcp2 = |e: io::Error| assert!(e.to_string().contains("TRANSPORT=tcp2"), "{e}");

        // Silent, like the old TCP server waiting for a request.
        let (mut client, _server) = pair();
        says_tcp2(recv_hello(&mut client, wait).unwrap_err());

        // Accepts and closes.
        let (mut client, server) = pair();
        drop(server);
        says_tcp2(recv_hello(&mut client, wait).unwrap_err());

        // A frame that isn't a hello: wrong id, wrong magic, wrong size.
        for (id, body) in [
            (1, b"RCP2\0\0\0\x01".to_vec()),
            (0, b"RCP1\0\0\0\x01".to_vec()),
            (0, b"RCP2".to_vec()),
        ] {
            let (mut client, mut server) = pair();
            send_frame(&mut server, id, &body).unwrap();
            says_tcp2(recv_hello(&mut client, wait).unwrap_err());
        }
    }

    #[test]
    fn id_blocks_are_positive_distinct_and_wrap() {
        assert_eq!(id_base(1), 1 << 24);
        assert_eq!(id_base(2), 2 << 24);
        assert_eq!(id_base(127), 127 << 24);
        assert_eq!(id_base(128), id_base(1), "wraps after 127 connections");
        assert_eq!(id_base(0), id_base(1));
        for conn in 0..300 {
            let base = id_base(conn);
            assert!(base > 0, "conn {conn}");
            // A whole block of IDs after base stays positive.
            assert!(base.checked_add(ID_BLOCK - 1).is_some(), "conn {conn}");
        }
    }
}
