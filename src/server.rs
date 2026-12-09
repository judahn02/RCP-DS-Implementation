mod requests;
mod rpc_runtime_server;
mod slots;
use rpc_runtime_server::{RpcServer};
use crate::functions::{flush, hash_compute, info, matrix_multiply, read, sorted_array, write};
use crate::shared_state::SharedState;
use crate::stubs::Param;
use crate::trace;

// use std::time::Instant;  // for the timing prints below

// Stubs: unpack the parameters, call the real function, pack its result.
// They return None (an error to the sender) if the parameters don't match.
// Each can print how long the function itself took (not counting packing or the network):
// uncomment the Instant import and the start/println lines in a stub to turn it back on.
fn hash_compute_stub(_state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [Param::U8s(data)] => {
            // let start = Instant::now();
            let hash = hash_compute(data);
            // println!("hash_compute: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::U8s(hash.into())].into())
        },
        _ => None,
    }
}

fn sorted_array_stub(_state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [Param::I32s(array)] => {
            // let start = Instant::now();
            let sorted = sorted_array(array);
            // println!("sorted_array: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::I32s(sorted)].into())
        },
        _ => None,
    }
}

fn matrix_multiply_stub(_state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        // Square n x n matrices only: both must hold exactly n * n values.
        [Param::F64s(mat_a), Param::F64s(mat_b), Param::I32(n)] => {
            let n = usize::try_from(*n).ok()?;
            if n == 0 || mat_a.len() != n * n || mat_b.len() != n * n {
                return None;
            }
            // let start = Instant::now();
            let product = matrix_multiply(mat_a, mat_b, n);
            // println!("matrix_multiply: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::F64s(product)].into())
        }
        _ => None,
    }
}

// ---- File function stubs ----
// The parameter checks and packing are done; the logic goes in functions.rs.
// The thread's state is passed through to the function.

fn read_stub(state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [Param::I32(offset), Param::I32(length)] => {
            // let start = Instant::now();
            let bytes = read(state, *offset, *length)?;
            // println!("read: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::U8s(bytes)].into())
        }
        _ => None,
    }
}

fn write_stub(state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [Param::I32(offset), Param::U8s(data)] => {
            // let start = Instant::now();
            let written = write(state, *offset, data)?;
            // println!("write: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::I32(written)].into())
        }
        _ => None,
    }
}

fn flush_stub(state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [] => {
            // let start = Instant::now();
            let status = flush(state)?;
            // println!("flush: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::I32(status)].into())
        }
        _ => None,
    }
}

fn info_stub(state: &mut SharedState, params: &[Param]) -> Option<Box<[Param]>> {
    match params {
        [] => {
            // let start = Instant::now();
            let json = info(state)?;
            // println!("info: {:.2} µs", start.elapsed().as_secs_f64() * 1_000_000.0);
            Some([Param::Chars(json.into())].into())
        }
        _ => None,
    }
}

pub fn server_main(args: &[String]) {
    // Checks and expects: server <port> [--trace <file>]
    let usage = || -> ! {
        eprintln!("usage: rcp_implementation server <port> [--trace <file>]");
        std::process::exit(1);
    };
    let Ok((args, trace_path)) = trace::take_trace_arg(args) else { usage() };
    let Some(port) = args.first().and_then(|p| p.parse::<u16>().ok()) else { usage() };
    if let Some(path) = &trace_path {
        if let Err(e) = trace::start_server(path) {
            eprintln!("error: could not start tracing to {path}: {e}");
            std::process::exit(1);
        }
        println!("tracing requests to {path}");
    }

    // Each worker thread gets its own clone of this state (see shared_state.rs).
    let state = match SharedState::new() {
        Ok(state) => state,
        Err(e) => {
            eprintln!("error: could not load the server's files: {e}");
            std::process::exit(1);
        }
    };
    // On Ctrl-C or kill (SIGINT/SIGTERM), save unflushed data before exiting, so restarting
    // the server to update it doesn't lose writes the clients were already told succeeded.
    let shutdown_state = state.clone();
    let handler = ctrlc::set_handler(move || {
        // Write out the last second of trace records too (if tracing).
        trace::flush_server();
        match shutdown_state.flush_to_disk() {
            Ok(true) => println!("\nshutting down: saved unflushed data"),
            Ok(false) => println!("\nshutting down: nothing to save"),
            Err(e) => eprintln!("\nshutting down: could not save data: {e}"),
        }
        std::process::exit(0);
    });
    if let Err(e) = handler {
        eprintln!("warning: unflushed data will be lost on Ctrl-C: {e}");
    }

    let mut server = RpcServer::new(port, state);
    // I wanted more potential for server stuff, 
    //.    so this is why I chose to do it this way.
    
    server.link("hash_compute", hash_compute_stub);
    server.link("sorted_array", sorted_array_stub);
    server.link("matrix_multiply", matrix_multiply_stub);
    server.link("read", read_stub);
    server.link("write", write_stub);
    server.link("flush", flush_stub);
    server.link("info", info_stub);
    
    server.initiate();
}