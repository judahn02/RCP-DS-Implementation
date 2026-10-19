mod client;
use client::client_main;

mod server;
use server::server_main;

mod functions;
mod stubs;

use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("client") => client_main(&args[1..]),
        Some("server") => server_main(&args[1..]),
        _ => {
            eprintln!("usage: rcp_implementation client/server [args...]");
            process::exit(1);
        }
    }
}
