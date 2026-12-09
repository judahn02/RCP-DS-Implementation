mod client;
use client::{client_main, nbd_main};

mod server;
use server::server_main;

mod functions;
mod shared_state;
mod stubs;
mod trace;
mod transport;

use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("client") => client_main(&args[1..]),
        Some("server") => server_main(&args[1..]),
        Some("nbd") => nbd_main(&args[1..]),
        _ => {
            eprintln!("usage: rcp_implementation client/server/nbd [args...]");
            process::exit(1);
        }
    }
}
