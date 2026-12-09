// How RPC messages travel between the bridge (or test client) and the server.
// The runtimes only see whole messages: Connection::send() one, Connection::recv() one.
// How a message is cut up and put back together is up to the transport.
//
// The transport is picked when building:
//   cargo build --release                  -> TCP (tcp.rs)
//   cargo build --release --features udp   -> UDP (udp.rs, not written yet)

#[cfg(not(feature = "udp"))]
mod tcp;
#[cfg(not(feature = "udp"))]
pub use tcp::{Connection, Listener, connect, find_server};

#[cfg(feature = "udp")]
compile_error!("the UDP transport (src/transport/udp.rs) isn't written yet; build without --features udp");
