// How RPC messages travel between the bridge (or test client) and the server.
// The runtimes only see whole messages: Connection::send() one, Connection::recv() one.
// How a message is cut up and put back together is up to the transport.
//
// The transport is picked when building:
//   cargo build --release                  -> TCP (tcp.rs)
//   cargo build --release --features udp   -> UDP (udp.rs)

#[cfg(not(feature = "udp"))]
mod tcp;
#[cfg(not(feature = "udp"))]
pub use tcp::{Connection, Listener, connect, find_server};

// udp.rs is also built for `cargo test`, so its tests run in a normal (TCP) build.
#[cfg(any(feature = "udp", test))]
pub mod udp;
