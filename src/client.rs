// the objective of this program 
// is to test the rcp runtime library
use rand::RngExt;

use crate::functions;

use std::time::Instant;


// Don't worry about these, they will be implemented later.
mod rpc_runtime_client;
#[allow(unused_imports)]
use rpc_runtime_client::{RpcClient, RpcError};


pub fn client_main(args: &[String]) {

    // Initializes testing data
    let mut rng = rand::rng(); let data: [u8; 64] =
			std::array::from_fn(|_|rng.random()); 
	let array: [i32; 1000] =
			std::array::from_fn(|_|rng.random_range(-1000..1000)); 
	let mat_a: [f64; 16] =
			std::array::from_fn(|_|rng.random_range(-10.0..10.0)); 
	let mat_b: [f64; 16] = 
			std::array::from_fn(|_|rng.random_range(-10.0..10.0));
	
    // Checks and expects: client <host> <port>
	let (host, port) = match args {
		[host, port, ..] if !host.is_empty() => match port.parse::<u16>() {
			Ok(port) => (host.as_str(), port),
			Err(_) => {
				eprintln!("error: port must be an integer from 0 to 65535, got '{port}'");
				std::process::exit(1);
			}
		},
		_ => {
			eprintln!("usage: rcp_implementation client <host> <port>");
			std::process::exit(1);
		}
	};

    // Initialize client
	let client = match RpcClient::new(host, port) {
		Ok(client) => client,
		Err(e) => {
			eprintln!("error: could not connect to {host}:{port}: {e:?}");
			std::process::exit(1);
		}
	};
 

	// client does not change, can we keep operations on it internally?
	// client will be made into a class(enum, or what ever it is). 
	
	// u8 is the length of one byte, char in rust is 4 bytes.
	// I added the middle parameter as a tuple so that it can be different sizes.
	// & for the arrays is needed because I don't want to give ownership over.
	// arrays pass over ther len size
	// Each call is timed from start to finish: request ID, request, heartbeats, and the network.
	let mut hash: [u8; 64] = [0; 64]; 
	let start = Instant::now();
	exit_on_error("hash_compute", client.call("hash_compute", (&data,), &mut hash));
	let hash_rpc_us = start.elapsed().as_secs_f64() * 1_000_000.0;
	
	let mut sorted_array: [i32; 1000] = [0; 1000]; 
	let start = Instant::now();
	exit_on_error("sorted_array", client.call("sorted_array", (&array,), &mut sorted_array));
	let sort_rpc_us = start.elapsed().as_secs_f64() * 1_000_000.0;
	
	// 4 is kept because the matrixes are stored in 1-D arrays.
	let mut result: [f64; 16] = [0.0; 16]; 
	let start = Instant::now();
	exit_on_error("matrix_multiply", client.call("matrix_multiply", (&mat_a, &mat_b, 4), &mut result));
	let matrix_rpc_us = start.elapsed().as_secs_f64() * 1_000_000.0;
	
	// Client side testing: generate the answers locally, timing only the function itself,
	// and compare them with the server's.
	let start = Instant::now();
	let local_hash = functions::hash_compute(&data);
	let hash_local_us = start.elapsed().as_secs_f64() * 1_000_000.0;

	let start = Instant::now();
	let local_sorted = functions::sorted_array(&array);
	let sort_local_us = start.elapsed().as_secs_f64() * 1_000_000.0;

	let start = Instant::now();
	let local_result = functions::matrix_multiply(&mat_a, &mat_b, 4);
	let matrix_local_us = start.elapsed().as_secs_f64() * 1_000_000.0;

	let hash_ok = check("hash_compute", hash == local_hash, hash_rpc_us, hash_local_us);
	let sort_ok = check("sorted_array", sorted_array[..] == *local_sorted, sort_rpc_us, sort_local_us);
	let matrix_ok = check("matrix_multiply", result[..] == *local_result, matrix_rpc_us, matrix_local_us);
	if !(hash_ok && sort_ok && matrix_ok) {
		std::process::exit(1);
	}

}

// Prints the error and exits with 1 if the call failed.
fn exit_on_error(name: &str, result: Result<(), RpcError>) {
	if let Err(e) = result {
		eprintln!("error: {name} failed: {e:?}");
		std::process::exit(1);
	}
}

// Prints whether the server's answer matched the local one, with both times.
fn check(name: &str, matches: bool, rpc_us: f64, local_us: f64) -> bool {
	let status = if matches { "ok" } else { "MISMATCH" };
	println!("{name:<16} {status:<9} rpc {rpc_us:>10.2} µs   local {local_us:>10.2} µs");
	matches
}
