// the objective of this program
// is to test the rcp runtime library
use rand::distr::{Distribution, Uniform};
use rand::rngs::StdRng;
use rand::{Rng, RngExt, SeedableRng};
use rand_distr::Zipf;

use crate::functions;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::time::Instant;


// Don't worry about these, they will be implemented later.
mod rpc_runtime_client;
#[allow(unused_imports)]
use rpc_runtime_client::{RpcClient, RpcError};

// The NBD bridge: lets the kernel use the storage server as /dev/nbd0 (see nbd_bridge.rs).
mod nbd_bridge;
pub use nbd_bridge::nbd_main;


// ---- Read/write test settings ----
// How many reads and writes to time, together.
const ITERATIONS: usize = 1000;
// The size of the server's data, filled before the test: the most the server holds.
// size=<MiB> on the command line fills less, for a quick run on a machine short on memory
// (the client and the server each keep a copy of it).
const FILE_SIZE: usize = crate::shared_state::MAX_DATA_SIZE;
const MIB: usize = 1024 * 1024;
// The largest single read or write. 32 MiB always fits in one 64 MiB message,
// even if every byte needs escaping (see stubs.rs).
const MAX_IO_SIZE: usize = 32 * 1024 * 1024;
// Zipf exponent for read and write sizes (with the zipf option): higher means more small sizes.
const ZIPF_EXPONENT: f64 = 1.0;
// The chance each step is a read; the rest are writes.
const READ_CHANCE: f64 = 0.5;
// The fill is sent in pieces this big.
const FILL_CHUNK: usize = 1024 * 1024;


pub fn client_main(args: &[String]) {
    // Checks and expects: client <host> <port> [old | bounds] [seed] [zipf | uniform] [size=<MiB>]
	let (host, port) = match args {
		[host, port, ..] if !host.is_empty() => match port.parse::<u16>() {
			Ok(port) => (host.as_str(), port),
			Err(_) => {
				eprintln!("error: port must be an integer from 0 to 65535, got '{port}'");
				std::process::exit(1);
			}
		},
		_ => usage(),
	};

    // Initialize client
	let mut client = match RpcClient::new(host, port) {
		Ok(client) => client,
		Err(e) => {
			eprintln!("error: could not connect to {host}:{port}: {e:?}");
			std::process::exit(1);
		}
	};

	// After the port, in any order: "old" runs the original function tests instead;
	// a number is the seed (random if left out); "zipf" or "uniform" picks the sizes (zipf if left out);
	// size=<MiB> fills only that much of the data (all FILE_SIZE bytes if left out).
	let mut old = false;
	let mut bounds = false;
	let mut seed = None;
	let mut sizes = SizeKind::Zipf;
	let mut file_size = FILE_SIZE;
	for arg in &args[2..] {
		match arg.as_str() {
			"old" => old = true,
			"bounds" => bounds = true,
			"zipf" => sizes = SizeKind::Zipf,
			"uniform" => sizes = SizeKind::Uniform,
			other => match other.strip_prefix("size=") {
				Some(mib) => {
					file_size = match mib.parse::<usize>() {
						Ok(mib) if (1..=FILE_SIZE / MIB).contains(&mib) => mib * MIB,
						_ => {
							eprintln!("error: size=<MiB> must be from 1 to {}, got '{mib}'", FILE_SIZE / MIB);
							std::process::exit(1);
						}
					}
				}
				None => seed = Some(other.parse::<u64>().unwrap_or_else(|_| usage())),
			},
		}
	}
	let passed = if bounds {
		bounds_test(&mut client)
	} else if old {
		old_test(&mut client)
	} else {
		rw_test(&mut client, seed.unwrap_or_else(|| rand::rng().random()), sizes, file_size)
	};
	if !passed {
		std::process::exit(1);
	}
}

fn usage() -> ! {
	eprintln!("usage: rcp_implementation client <host> <port> [old | bounds] [seed] [zipf | uniform] [size=<MiB>]");
	std::process::exit(1);
}

// ---- Bounds test ----

// Sends reads and writes inside the store, at its very end, and outside it (past the end, negative,
// too large), and checks that the server accepts exactly the ones inside. For each accepted one
// that moves data, prints the system call the server's file storage should make, as
// "expect: pread64|pwrite64 <count> <offset>", for scripts/bounds_strace.sh to compare with what
// the server really made. Run it against a fresh server: it writes at the start and the end of the
// store (with memory storage, the server then holds all 256 MiB).
fn bounds_test(client: &mut RpcClient) -> bool {
	const MAX: i32 = crate::shared_state::MAX_DATA_SIZE as i32;
	const B: i32 = 4096;
	// (inside the store?, what, offset, length); writes send length bytes.
	let requests: [(bool, &str, i32, i32); 14] = [
		(true, "write", 0, B),
		(true, "read", 0, B),
		(true, "write", MAX - B, B), // its last byte is the store's last byte
		(true, "read", MAX - B, B),
		(true, "read", MAX, 0), // empty, at the very end: allowed, and needs no system call
		(false, "read", MAX - B + 1, B), // one byte past the end
		(false, "write", MAX - B + 1, B),
		(false, "read", MAX, 1),
		(false, "read", -1, 10),
		(false, "read", 0, -1),
		(false, "write", -B, B),
		(false, "read", i32::MAX, 1),
		(false, "write", i32::MAX, 1),
		(false, "read", 0, i32::MAX), // 2 GiB: refused before the server makes a buffer for it
	];
	println!("{:<8}{:>12}{:>12}  {:<9}{}", "request", "offset", "length", "expected", "result");
	let mut passed = true;
	for (inside, name, offset, length) in requests {
		let result = if name == "read" {
			let mut bytes: Box<[u8]> = Box::new([]);
			client.call("read", (offset, length), &mut bytes).map(|()| bytes.len() == length as usize)
		} else {
			let data = vec![0x5Au8; length.max(0) as usize];
			let mut written = 0i32;
			client.call("write", (offset, &data[..]), &mut written).map(|()| written == length)
		};
		let (outcome, ok) = match result {
			Ok(true) => ("accepted", inside),
			Ok(false) => ("accepted, wrong size", false),
			Err(RpcError::Failed) => ("refused", !inside),
			Err(e) => {
				println!("{name:<8}{offset:>12}{length:>12}  error: {e:?}");
				passed = false;
				continue;
			}
		};
		let expected = if inside { "accepted" } else { "refused" };
		println!("{name:<8}{offset:>12}{length:>12}  {expected:<9}{outcome}{}", if ok { "" } else { "  <-- WRONG" });
		passed &= ok;
		if inside && ok && length > 0 {
			let call = if name == "read" { "pread64" } else { "pwrite64" };
			println!("expect: {call} {length} {offset}");
		}
	}
	println!("{}", if passed { "bounds: every request inside the store was accepted, every one outside refused" }
		else { "bounds: FAILED" });
	passed
}

// ---- Read/write test ----

// Which size distribution the test uses, picked on the command line.
#[derive(Clone, Copy)]
enum SizeKind {
	Zipf,
	Uniform,
}

impl SizeKind {
	fn name(self) -> &'static str {
		match self {
			SizeKind::Zipf => "zipf",
			SizeKind::Uniform => "uniform",
		}
	}
}

// Read and write sizes from 1 to MAX_IO_SIZE bytes. To add another distribution, add a variant
// here and to SizeKind, and a line to each match below.
#[derive(Clone, Copy)]
enum SizeDistribution {
	// Most sizes small; ZIPF_EXPONENT sets how strongly.
	Zipf(Zipf<f64>),
	// Every size equally likely.
	Uniform(Uniform<usize>),
}

impl SizeDistribution {
	fn new(kind: SizeKind) -> SizeDistribution {
		match kind {
			SizeKind::Zipf => SizeDistribution::Zipf(
				Zipf::new(MAX_IO_SIZE as f64, ZIPF_EXPONENT).expect("MAX_IO_SIZE >= 1 and ZIPF_EXPONENT >= 0"),
			),
			SizeKind::Uniform => SizeDistribution::Uniform(
				Uniform::new_inclusive(1, MAX_IO_SIZE).expect("MAX_IO_SIZE >= 1"),
			),
		}
	}
}

// This is what lets run_ops take it: anything that implements Distribution<usize> works there.
impl Distribution<usize> for SizeDistribution {
	fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> usize {
		match self {
			// Zipf gives whole numbers as f64, so `as usize` loses nothing.
			SizeDistribution::Zipf(zipf) => zipf.sample(rng) as usize,
			SizeDistribution::Uniform(uniform) => uniform.sample(rng),
		}
	}
}

// Fills the server's data, then times ITERATIONS random reads and writes.
// Every read is checked against a local copy of what the data should be.
// Single client only: another client writing at the same time would make the check fail.
// Returns true if nothing failed and every result matched.
// file_size is how much of the data to fill and use: FILE_SIZE unless size=<MiB> was given.
fn rw_test(client: &mut RpcClient, seed: u64, kind: SizeKind, file_size: usize) -> bool {
	// Print the seed first, so a run can be repeated exactly with: client <host> <port> <seed> <sizes>
	println!("seed {seed}, {} sizes", kind.name());
	let mut rng = StdRng::seed_from_u64(seed);

	// Read and write sizes. run_ops takes any Distribution<usize>, so they can also differ.
	let read_sizes = SizeDistribution::new(kind);
	let write_sizes = SizeDistribution::new(kind);

	let Some(mut expected) = fill(client, &mut rng, file_size) else { return false };
	println!("filled and flushed {file_size} bytes; running {ITERATIONS} operations");

	let results = run_ops(client, &mut rng, &mut expected, &read_sizes, &write_sizes);
	let passed = results.report();

	// Every call, one row each, for plot_results.py. Written after the loop, so it isn't timed.
	let csv_path = format!("results_seed{seed}_{}.csv", kind.name());
	match write_csv(&csv_path, &results.calls) {
		Ok(()) => println!("wrote {csv_path}"),
		Err(e) => eprintln!("warning: could not write {csv_path}: {e}"),
	}
	passed
}

// Fills the first file_size bytes of the server's data with random bytes, flushes it to disk,
// and checks info.
// Returns the bytes, as the local copy the reads are checked against. None if any step fails.
fn fill(client: &mut RpcClient, rng: &mut StdRng, file_size: usize) -> Option<Vec<u8>> {
	let mut expected = vec![0u8; file_size];
	rng.fill(&mut expected[..]);

	for (i, chunk) in expected.chunks(FILL_CHUNK).enumerate() {
		let offset = (i * FILL_CHUNK) as i32;
		let mut written = 0i32;
		if let Err(e) = client.call("write", (offset, chunk), &mut written) {
			eprintln!("error: fill: write at {offset} failed: {e:?}");
			return None;
		}
		if written as usize != chunk.len() {
			eprintln!("error: fill: write at {offset} wrote {written} of {} bytes", chunk.len());
			return None;
		}
	}

	let mut status = 0i32;
	if let Err(e) = client.call("flush", (), &mut status) {
		eprintln!("error: fill: flush failed: {e:?}");
		return None;
	}

	let mut info = String::new();
	if let Err(e) = client.call("info", (), &mut info) {
		eprintln!("error: fill: info failed: {e:?}");
		return None;
	}
	// The server's data can be bigger than what was filled (with size=, after a bigger run).
	let server_size = info
		.strip_prefix("{\"file_size\": ")
		.and_then(|rest| rest.strip_suffix(", \"needs_flush\": false}"))
		.and_then(|n| n.parse::<usize>().ok());
	if !server_size.is_some_and(|n| n >= file_size) {
		eprintln!("error: fill: info returned {info}, expected file_size of at least {file_size} and needs_flush false");
		return None;
	}
	Some(expected)
}

// One timed call, for the CSV.
struct Call {
	op: &'static str, // "read" or "write"
	offset: usize,
	size: usize,
	us: f64,
	// False if the call failed. Its time is still recorded here, but not in read_us/write_us.
	ok: bool,
}

// What run_ops measured.
struct OpResults {
	// Every call in order, failed ones included.
	calls: Vec<Call>,
	// How long each successful call took, in µs. Failed calls are left out.
	read_us: Vec<f64>,
	write_us: Vec<f64>,
	// Failed calls: [writes, reads].
	failed: [usize; 2],
	// Calls that succeeded with the wrong result: read bytes that differ from the local copy,
	// or a write that reports the wrong byte count.
	mismatched: usize,
	// False once the local copy can't be trusted: a write failed in a way that leaves it unknown
	// whether the server applied it. Reads after that aren't checked.
	check_valid: bool,
}

// The timed loop. Each step is a read or a write at a random offset, with a size from the
// matching distribution. Only the call itself is timed: making data and checking results are not.
fn run_ops(
	client: &mut RpcClient,
	rng: &mut StdRng,
	expected: &mut [u8],
	read_sizes: &impl Distribution<usize>,
	write_sizes: &impl Distribution<usize>,
) -> OpResults {
	let mut results = OpResults {
		calls: Vec::with_capacity(ITERATIONS),
		read_us: Vec::new(),
		write_us: Vec::new(),
		failed: [0, 0],
		mismatched: 0,
		check_valid: true,
	};

	for _ in 0..ITERATIONS {
		if rng.random_bool(READ_CHANCE) {
			// Read: offset is picked so offset + length stays inside the filled part.
			let length = read_sizes.sample(rng).min(MAX_IO_SIZE).min(expected.len());
			let offset = rng.random_range(0..=expected.len() - length);
			let mut bytes: Box<[u8]> = Box::new([]);

			let start = Instant::now();
			let result = client.call("read", (offset as i32, length as i32), &mut bytes);
			let us = start.elapsed().as_secs_f64() * 1_000_000.0;

			results.calls.push(Call { op: "read", offset, size: length, us, ok: result.is_ok() });
			match result {
				Ok(()) => {
					results.read_us.push(us);
					if results.check_valid && *bytes != expected[offset..offset + length] {
						results.mismatched += 1;
					}
				}
				Err(e) => {
					eprintln!("warning: read({offset}, {length}) failed: {e:?}");
					results.failed[1] += 1;
				}
			}
		} else {
			// Write: random bytes, at an offset where they fit inside the filled part.
			let length = write_sizes.sample(rng).min(MAX_IO_SIZE).min(expected.len());
			let offset = rng.random_range(0..=expected.len() - length);
			let mut data = vec![0u8; length];
			rng.fill(&mut data[..]);
			let mut written = 0i32;

			let start = Instant::now();
			let result = client.call("write", (offset as i32, &data[..]), &mut written);
			let us = start.elapsed().as_secs_f64() * 1_000_000.0;

			results.calls.push(Call { op: "write", offset, size: length, us, ok: result.is_ok() });
			match result {
				Ok(()) if written as usize == length => {
					results.write_us.push(us);
					expected[offset..offset + length].copy_from_slice(&data);
				}
				Ok(()) => {
					// The server wrote something, but not what was asked: the local copy is now unknown.
					eprintln!("warning: write({offset}, {length} bytes) reported {written} bytes");
					results.write_us.push(us);
					results.mismatched += 1;
					results.check_valid = false;
				}
				// FAILED means the server's write function returned None, so nothing changed.
				Err(RpcError::Failed) => {
					eprintln!("warning: write({offset}, {length} bytes) failed on the server");
					results.failed[0] += 1;
				}
				// Anything else (network, timeout, ...) may have happened after the server wrote.
				Err(e) => {
					eprintln!("warning: write({offset}, {length} bytes) failed: {e:?}");
					results.failed[0] += 1;
					results.check_valid = false;
				}
			}
		}
	}
	results
}

impl OpResults {
	// Prints the timings, failures and read check. Returns true if nothing failed or mismatched.
	fn report(&self) -> bool {
		println!("{:<6} {:>6} {:>12} {:>12} {:>12}", "op", "count", "mean µs", "median µs", "std µs");
		print_stats("read", &self.read_us);
		print_stats("write", &self.write_us);

		let [failed_writes, failed_reads] = self.failed;
		println!("failed [f-w, f-r]: [{failed_writes}, {failed_reads}]");

		let matched = self.check_valid && self.mismatched == 0;
		if !self.check_valid {
			println!("result check: UNKNOWN (a write failed in a way that left the data unknown)");
		} else if matched {
			println!("result check: MATCHED (every read returned the expected bytes)");
		} else {
			println!("result check: MISMATCHED ({} wrong results)", self.mismatched);
		}
		matched && failed_writes == 0 && failed_reads == 0
	}
}

// Writes calls as CSV: a header row, then op,offset,size,us,ok for each call.
// Replaces the file if it exists. BufWriter collects small writes into big ones.
fn write_csv(path: &str, calls: &[Call]) -> io::Result<()> {
	let mut out = BufWriter::new(File::create(path)?);
	writeln!(out, "op,offset,size,us,ok")?;
	for call in calls {
		writeln!(out, "{},{},{},{:.2},{}", call.op, call.offset, call.size, call.us, call.ok)?;
	}
	out.flush() // BufWriter's flush: hand the last collected bytes to the file
}

fn print_stats(op: &str, times_us: &[f64]) {
	match stats(times_us) {
		Some((mean, median, std)) => {
			println!("{op:<6} {:>6} {mean:>12.2} {median:>12.2} {std:>12.2}", times_us.len());
		}
		None => println!("{op:<6} {:>6} {:>12} {:>12} {:>12}", 0, "-", "-", "-"),
	}
}

// Mean, median, and sample standard deviation (divides by n - 1). None if there are no values.
fn stats(values: &[f64]) -> Option<(f64, f64, f64)> {
	let n = values.len();
	if n == 0 {
		return None;
	}
	let mean = values.iter().sum::<f64>() / n as f64;

	let mut sorted = values.to_vec();
	sorted.sort_by(f64::total_cmp);
	let median = if n % 2 == 1 { sorted[n / 2] } else { (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0 };

	let std = if n < 2 {
		0.0
	} else {
		let squares: f64 = values.iter().map(|v| (v - mean).powi(2)).sum();
		(squares / (n - 1) as f64).sqrt()
	};
	Some((mean, median, std))
}

// ---- The original tests: hash_compute, sorted_array and matrix_multiply ----

// Calls each function on the server and checks the answer against running it locally.
// Returns true if every answer matched.
fn old_test(client: &mut RpcClient) -> bool {
    // Initializes testing data
    let mut rng = rand::rng(); let data: [u8; 64] =
			std::array::from_fn(|_|rng.random());
	let array: [i32; 1000] =
			std::array::from_fn(|_|rng.random_range(-1000..1000));
	let mat_a: [f64; 16] =
			std::array::from_fn(|_|rng.random_range(-10.0..10.0));
	let mat_b: [f64; 16] =
			std::array::from_fn(|_|rng.random_range(-10.0..10.0));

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
	hash_ok && sort_ok && matrix_ok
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
