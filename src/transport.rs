// How RPC messages travel between the bridge (or test client) and the server.
// The runtimes only see whole messages: Connection::send() one, Connection::recv() one.
// How a message is cut up and put back together is up to the transport.
//
// The transport is picked when building:
//   cargo build --release                  -> TCP (tcp.rs)
//   cargo build --release --features udp   -> UDP (udp.rs)
//   cargo build --release --features tcp2  -> tcp2 (tcp2.rs): one TCP connection per bridge, kept open.
//     Its front ends use frames (tcp2::send_frame/recv_frame) instead of Connection.

#[cfg(all(feature = "udp", feature = "tcp2"))]
compile_error!("pick one transport: the udp and tcp2 features can't both be on");

#[cfg(not(any(feature = "udp", feature = "tcp2")))]
mod tcp;
#[cfg(not(any(feature = "udp", feature = "tcp2")))]
pub use tcp::{Connection, Listener, connect, find_server};

// udp.rs is also built for `cargo test`, so its tests run in a normal (TCP) build.
#[cfg(any(feature = "udp", test))]
pub mod udp;

// tcp2.rs is also built for `cargo test`, so its tests run in every build.
#[cfg(any(feature = "tcp2", test))]
pub mod tcp2;
