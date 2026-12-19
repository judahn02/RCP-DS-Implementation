// The TCP transport: one connection per message exchange.
// Every message, both directions: a 4-byte big-endian length, then that many bytes.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::Duration;

// How long to wait on a silent peer before giving up on a connection (also the connect timeout).
const READ_TIMEOUT: Duration = Duration::from_secs(10);

// Messages longer than this are rejected, so a bad length can't make the reader allocate huge buffers.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

pub struct Connection {
    stream: TcpStream,
}

pub struct Listener {
    listener: TcpListener,
}

// Finds the server's address and checks that it answers.
// A name like localhost can have several addresses (IPv6 and IPv4); the first one that answers is kept.
// The test connection is closed before returning either way, so no port is left open.
pub fn find_server(host: &str, port: u16) -> io::Result<SocketAddr> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "host has no address");
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, READ_TIMEOUT) {
            Ok(test) => {
                drop(test);
                return Ok(addr);
            }
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

// Opens a new connection to the server.
pub fn connect(addr: &SocketAddr) -> io::Result<Connection> {
    Connection::new(TcpStream::connect_timeout(addr, READ_TIMEOUT)?)
}

impl Listener {
    pub fn bind(port: u16) -> io::Result<Listener> {
        Ok(Listener { listener: TcpListener::bind(("0.0.0.0", port))? })
    }

    // Waits for the next client connection. Several threads can wait on one listener.
    pub fn accept(&self) -> io::Result<(Connection, SocketAddr)> {
        let (stream, addr) = self.listener.accept()?;
        Ok((Connection::new(stream)?, addr))
    }
}

impl Connection {
    fn new(stream: TcpStream) -> io::Result<Connection> {
        // Send each message right away instead of waiting to batch it (Nagle's algorithm).
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        Ok(Connection { stream })
    }

    // Sends one message. Length and body go out in one write, so they travel together.
    pub fn send(&mut self, body: &[u8]) -> io::Result<()> {
        // The receiver refuses anything bigger, and the 4-byte length couldn't hold much more.
        if body.len() > MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "message too big to send"));
        }
        self.stream.write_all(&[&(body.len() as u32).to_be_bytes()[..], body].concat())
    }

    // Reads one message. None means the other side closed before sending one.
    pub fn recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut len = [0u8; 4];
        match self.stream.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
        }
        let mut body = vec![0u8; len];
        self.stream.read_exact(&mut body)?;
        Ok(Some(body))
    }

    // Ends the exchange now instead of when the Connection is dropped. Errors are ignored:
    // the other side may already have closed.
    pub fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}
