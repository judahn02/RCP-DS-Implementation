// NBD bridge: lets the Linux kernel use the RPC storage server as a disk.
//
//   mkfs / mount / dd -> /dev/nbd0 -> kernel NBD driver
//       -> (NBD protocol over TCP, from nbd-client) -> this bridge
//       -> (RPC: read / write / flush) -> storage server
//
// To the kernel, this bridge is an NBD server. To the storage server, it's an ordinary RPC client.
// The storage server doesn't know NBD exists.
//
// Protocol: https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md
// Only the "fixed newstyle" handshake and simple replies are supported, which is all nbd-client needs.
// Every number on the wire is big-endian.
//
// Usage on the client machine:
//   sudo modprobe nbd
//   rcp_implementation nbd <server host> <server port> [listen port, default 10809] [--trace <file> [--sizes]]
//   sudo nbd-client localhost 10809 /dev/nbd0      (disconnect with: sudo nbd-client -d /dev/nbd0)
// --sizes (with --trace): also count the J bytes in each read's and write's block, so
// trace_report.py can work out what the call and the reply would take in both wire formats.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread;

use super::rpc_runtime_client::{CallTrace, RpcClient, RpcError};
use crate::shared_state::MAX_DATA_SIZE;
use crate::trace::{self, BridgeRecord, now_ns};

// The disk's size, sent to the kernel during the handshake. It can't change while connected.
// The same as the most data the storage server will hold. A multiple of 512, as disks need.
const DISK_SIZE: u64 = MAX_DATA_SIZE as u64;

// The largest single read or write the bridge accepts. The kernel sends 128 KiB or less by default.
// Must stay well below the RPC message limit (64 MiB), since a write's bytes may grow when packed.
const MAX_REQUEST: u32 = 32 * 1024 * 1024;

// The NBD port nbd-client connects to unless told otherwise.
const DEFAULT_LISTEN_PORT: u16 = 10809;

// How many requests the bridge works on at once. The kernel sends requests without waiting for
// replies (fio keeps 16 outstanding at iodepth 16), and NBD lets replies go back in any order, so
// each worker makes its own RPC call and replies as soon as it's done. 1 would handle them one at
// a time, as the bridge used to.
const WORKERS: usize = 16;

// ---- Handshake constants ----
const NBDMAGIC: u64 = 0x4e42444d41474943; // "NBDMAGIC"
const IHAVEOPT: u64 = 0x49484156454F5054; // "IHAVEOPT": also starts every option the client sends
const OPTION_REPLY_MAGIC: u64 = 0x0003e889045565a9;

// Handshake flags (server -> client) and client flags (client -> server).
const FLAG_FIXED_NEWSTYLE: u16 = 1 << 0;
const FLAG_NO_ZEROES: u16 = 1 << 1;
const FLAG_C_NO_ZEROES: u32 = 1 << 1;

// Options the client can send. Anything else gets REP_ERR_UNSUP.
const OPT_EXPORT_NAME: u32 = 1; // the old way to finish the handshake
const OPT_ABORT: u32 = 2;
const OPT_INFO: u32 = 6; // like GO, but stays in the handshake afterwards
const OPT_GO: u32 = 7; // the current way to finish the handshake

// Option reply types.
const REP_ACK: u32 = 1;
const REP_INFO: u32 = 3;
const REP_ERR_UNSUP: u32 = (1 << 31) | 1;
const INFO_EXPORT: u16 = 0; // REP_INFO payload: the disk's size and transmission flags

// Options longer than this are refused, so a bad length can't make the bridge allocate a lot.
const MAX_OPTION_LENGTH: u32 = 64 * 1024;

// Transmission flags: what the disk supports. Sent during the handshake.
const FLAG_HAS_FLAGS: u16 = 1 << 0; // always set
const FLAG_SEND_FLUSH: u16 = 1 << 2; // the kernel may send CMD_FLUSH
const TRANSMISSION_FLAGS: u16 = FLAG_HAS_FLAGS | FLAG_SEND_FLUSH;

// ---- Transmission constants ----
const REQUEST_MAGIC: u32 = 0x25609513;
const SIMPLE_REPLY_MAGIC: u32 = 0x67446698;

const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_DISC: u16 = 2;
const CMD_FLUSH: u16 = 3;

// Error codes in replies are Linux errno values.
const EIO: u32 = 5;
const EINVAL: u32 = 22;
const ENOSPC: u32 = 28;

pub fn nbd_main(args: &[String]) {
	let Ok((args, trace_path)) = trace::take_trace_arg(args) else { usage() };
	let count_j = args.iter().any(|a| a == "--sizes");
	let args: Vec<String> = args.into_iter().filter(|a| a != "--sizes").collect();
	if count_j && trace_path.is_none() {
		eprintln!("error: --sizes needs --trace: the counts go in the trace");
		std::process::exit(1);
	}
	let (host, port, listen_port) = match args.as_slice() {
		[host, port, rest @ ..] if rest.len() <= 1 => {
			let port = port.parse::<u16>().unwrap_or_else(|_| usage());
			let listen_port = match rest.first() {
				Some(p) => p.parse::<u16>().unwrap_or_else(|_| usage()),
				None => DEFAULT_LISTEN_PORT,
			};
			(host.as_str(), port, listen_port)
		}
		_ => usage(),
	};

	let mut client = match RpcClient::new(host, port) {
		Ok(client) => client,
		Err(e) => {
			eprintln!("error: could not connect to the storage server at {host}:{port}: {e:?}");
			std::process::exit(1);
		}
	};

	// Only this machine can connect: the disk has no password, so it isn't offered to the network.
	let listener = match TcpListener::bind(("127.0.0.1", listen_port)) {
		Ok(listener) => listener,
		Err(e) => {
			eprintln!("error: could not listen on port {listen_port}: {e}");
			std::process::exit(1);
		}
	};
	if let Some(path) = &trace_path {
		if let Err(e) = trace::start_bridge(path) {
			eprintln!("error: could not start tracing to {path}: {e}");
			std::process::exit(1);
		}
		println!("tracing requests to {path}");
		if count_j {
			println!("counting the J bytes in each block (--sizes)");
		}
	}
	println!("NBD bridge: {} MiB disk on {host}:{port}", DISK_SIZE / (1024 * 1024));
	println!("listening on 127.0.0.1:{listen_port}; connect with: sudo nbd-client localhost {listen_port} /dev/nbd0");

	// One NBD connection at a time. nbd-client keeps its connection open until the disk is disconnected.
	for stream in listener.incoming() {
		let result = stream.and_then(|stream| {
			let peer = stream.peer_addr()?;
			println!("connection from {peer}");
			serve(&mut client, host, port, stream, count_j)
		});
		match result {
			Ok(()) => println!("connection closed"),
			Err(e) => eprintln!("warning: connection ended: {e}"),
		}
		// The disk was disconnected: write out the last trace records (if tracing).
		trace::flush_bridge();
	}
}

fn usage() -> ! {
	eprintln!(
		"usage: rcp_implementation nbd <server host> <server port> [listen port, default {DEFAULT_LISTEN_PORT}] [--trace <file> [--sizes]]"
	);
	std::process::exit(1);
}

// One NBD connection: the handshake, then requests until the client disconnects.
// client makes the final flush; the workers each connect their own to host:port.
// count_j: count the J bytes in each block for the trace (--sizes).
fn serve(client: &mut RpcClient, host: &str, port: u16, mut stream: TcpStream, count_j: bool) -> io::Result<()> {
	stream.set_nodelay(true)?;
	if handshake(&mut stream)? {
		transmission(client, host, port, stream, count_j)?;
	}
	Ok(())
}

// ---- Handshake ----

// Agrees with the client on which disk to use. Returns true if the client is ready to send
// requests, false if it gave up (OPT_ABORT).
fn handshake(stream: &mut TcpStream) -> io::Result<bool> {
	// Server greeting: the two magic numbers and what this server supports.
	let mut greeting = Vec::with_capacity(18);
	greeting.extend_from_slice(&NBDMAGIC.to_be_bytes());
	greeting.extend_from_slice(&IHAVEOPT.to_be_bytes());
	greeting.extend_from_slice(&(FLAG_FIXED_NEWSTYLE | FLAG_NO_ZEROES).to_be_bytes());
	stream.write_all(&greeting)?;

	// The client's flags. NO_ZEROES means: skip 124 padding bytes after OPT_EXPORT_NAME.
	let client_flags = read_u32(stream)?;
	let no_zeroes = client_flags & FLAG_C_NO_ZEROES != 0;

	// Options, until one finishes the handshake.
	loop {
		if read_u64(stream)? != IHAVEOPT {
			return Err(invalid("option without IHAVEOPT"));
		}
		let option = read_u32(stream)?;
		let length = read_u32(stream)?;
		if length > MAX_OPTION_LENGTH {
			return Err(invalid("option too long"));
		}
		let mut data = vec![0u8; length as usize];
		stream.read_exact(&mut data)?;

		match option {
			// The old way: the reply is just the size and flags, then requests start.
			// The export name in data is ignored: there's only one disk.
			OPT_EXPORT_NAME => {
				let mut reply = Vec::with_capacity(10 + 124);
				reply.extend_from_slice(&DISK_SIZE.to_be_bytes());
				reply.extend_from_slice(&TRANSMISSION_FLAGS.to_be_bytes());
				if !no_zeroes {
					reply.extend_from_slice(&[0u8; 124]);
				}
				stream.write_all(&reply)?;
				return Ok(true);
			}
			// The current way: describe the disk, acknowledge, and (for GO) start requests.
			// data holds the export name and which details the client wants; the disk's size
			// and flags are always sent, so the rest is ignored.
			OPT_GO | OPT_INFO => {
				let mut info = Vec::with_capacity(12);
				info.extend_from_slice(&INFO_EXPORT.to_be_bytes());
				info.extend_from_slice(&DISK_SIZE.to_be_bytes());
				info.extend_from_slice(&TRANSMISSION_FLAGS.to_be_bytes());
				option_reply(stream, option, REP_INFO, &info)?;
				option_reply(stream, option, REP_ACK, &[])?;
				if option == OPT_GO {
					return Ok(true);
				}
			}
			OPT_ABORT => {
				// The client may already have closed, so a failed reply doesn't matter.
				let _ = option_reply(stream, option, REP_ACK, &[]);
				return Ok(false);
			}
			// Everything else (structured replies, listing exports, TLS, ...) is unsupported.
			// Clients fall back to what's offered.
			_ => option_reply(stream, option, REP_ERR_UNSUP, &[])?,
		}
	}
}

// Option reply: magic, which option it answers, reply type, payload length, payload.
fn option_reply(stream: &mut TcpStream, option: u32, reply_type: u32, payload: &[u8]) -> io::Result<()> {
	let mut reply = Vec::with_capacity(20 + payload.len());
	reply.extend_from_slice(&OPTION_REPLY_MAGIC.to_be_bytes());
	reply.extend_from_slice(&option.to_be_bytes());
	reply.extend_from_slice(&reply_type.to_be_bytes());
	reply.extend_from_slice(&(payload.len() as u32).to_be_bytes());
	reply.extend_from_slice(payload);
	stream.write_all(&reply)
}

// ---- Transmission ----

// One request from the kernel. 28 bytes on the wire, followed by the data for writes.
struct Request {
	command: u16,
	// Chosen by the client; sent back in the reply so it can match replies to requests.
	cookie: u64,
	offset: u64,
	length: u32,
}

// One request the reader has taken in, waiting for a worker.
struct Job {
	request: Request,
	// A write's data (read off the socket by the reader); empty for the rest.
	data: Vec<u8>,
	// B0: when the request's header was read. 0 when not tracing.
	received: u64,
}

// Handles requests until the client sends CMD_DISC or closes the connection, up to WORKERS at once.
//   - This thread is the reader: it reads each request (and a write's data) off the socket, in
//     order, and queues it.
//   - WORKERS worker threads each take a request, make the RPC call with their own RpcClient, and
//     write the reply. Replies go back in whatever order the calls finish; the cookie tells the
//     kernel which request each one answers. The socket's writing side is behind a lock, so two
//     replies never mix.
// A flush covers every write already replied to (its data is on the server by then), which is what
// NBD asks; it doesn't wait for writes still in progress. On CMD_DISC the reader stops, the workers
// finish what's queued, and then the last flush is made with client.
fn transmission(client: &mut RpcClient, host: &str, port: u16, stream: TcpStream, count_j: bool) -> io::Result<()> {
	let tracing = trace::bridge_on();
	// Each worker's own connection to the server, made before any request is taken.
	let mut clients = Vec::with_capacity(WORKERS);
	for _ in 0..WORKERS {
		clients.push(RpcClient::new(host, port).map_err(|e| {
			io::Error::other(format!("a worker could not connect to the storage server: {e:?}"))
		})?);
	}
	let writer = Mutex::new(stream.try_clone()?);
	// The first error writing a reply, if any: the connection is broken then.
	let write_error: Mutex<Option<io::Error>> = Mutex::new(None);
	// Bounded: when every worker is busy and the queue is full, the reader waits.
	let (queue, jobs) = mpsc::sync_channel::<Job>(WORKERS);
	let jobs = Mutex::new(jobs);

	let ended = thread::scope(|scope| {
		for mut worker_client in clients {
			let (jobs, writer, write_error) = (&jobs, &writer, &write_error);
			scope.spawn(move || {
				work(&mut worker_client, jobs, writer, write_error, tracing, count_j);
			});
		}
		let ended = read_requests(stream, &queue, tracing);
		// Closing the queue lets the workers finish what's in it and stop; the scope then waits for them.
		drop(queue);
		ended
	});

	if let Some(e) = write_error.into_inner().unwrap() {
		return Err(e);
	}
	if ended? {
		// CMD_DISC: no reply. Save what was written before letting go.
		let _ = nbd_flush(client, None);
	}
	Ok(())
}

// The reader: reads requests off the socket and queues them, until CMD_DISC (returns true) or the
// client closes the connection (returns false).
fn read_requests(mut stream: TcpStream, queue: &mpsc::SyncSender<Job>, tracing: bool) -> io::Result<bool> {
	loop {
		let mut header = [0u8; 28];
		match stream.read_exact(&mut header) {
			Ok(()) => {}
			// Closed without CMD_DISC: stop, but with no final flush, as before.
			Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
			Err(e) => return Err(e),
		}
		// B0: the request's header has been read. Only used when tracing.
		let received = if tracing { now_ns() } else { 0 };
		// Layout: magic u32, command flags u16, command u16, cookie u64, offset u64, length u32.
		// The command flags (like FUA) are ignored: none are offered in TRANSMISSION_FLAGS.
		if u32::from_be_bytes(header[0..4].try_into().unwrap()) != REQUEST_MAGIC {
			return Err(invalid("request with the wrong magic"));
		}
		let request = Request {
			command: u16::from_be_bytes(header[6..8].try_into().unwrap()),
			cookie: u64::from_be_bytes(header[8..16].try_into().unwrap()),
			offset: u64::from_be_bytes(header[16..24].try_into().unwrap()),
			length: u32::from_be_bytes(header[24..28].try_into().unwrap()),
		};
		let mut data = Vec::new();
		match request.command {
			CMD_DISC => return Ok(true),
			CMD_WRITE => {
				// The data follows the header, and must be read even if the write is refused,
				// or it would be mistaken for the next request.
				if request.length > MAX_REQUEST {
					return Err(invalid("write too large"));
				}
				data = vec![0u8; request.length as usize];
				stream.read_exact(&mut data)?;
			}
			_ => {}
		}
		if queue.send(Job { request, data, received }).is_err() {
			return Err(io::Error::other("the workers stopped"));
		}
	}
}

// A worker: takes requests off the queue until it's closed and empty, and answers each one.
fn work(
	client: &mut RpcClient,
	jobs: &Mutex<Receiver<Job>>,
	writer: &Mutex<TcpStream>,
	write_error: &Mutex<Option<io::Error>>,
	tracing: bool,
	count_j: bool,
) {
	loop {
		// The lock is only held while taking one job, not while working on it.
		let next = jobs.lock().unwrap().recv();
		let Ok(Job { request, data, received }) = next else { return };
		let mut call = CallTrace::default();

		// The NBD error and the reply's data, and (for the commands that are traced) the block that
		// went with the request: a read's data or a write's, kept for counting its J bytes.
		let (error, reply, block) = match request.command {
			CMD_READ => match nbd_read(client, &request, tracing.then_some(&mut call)) {
				Ok(bytes) => (0, bytes.into_vec(), Some(Vec::new())),
				Err(error) => (error, Vec::new(), Some(Vec::new())),
			},
			CMD_WRITE => {
				let error = nbd_write(client, &request, &data, tracing.then_some(&mut call)).err().unwrap_or(0);
				(error, Vec::new(), Some(data))
			}
			CMD_FLUSH => {
				let error = nbd_flush(client, tracing.then_some(&mut call)).err().unwrap_or(0);
				(error, Vec::new(), Some(Vec::new()))
			}
			// Trim, write zeroes, etc. aren't offered, so a client shouldn't send them.
			_ => (EINVAL, Vec::new(), None),
		};
		let sent = simple_reply(&mut writer.lock().unwrap(), request.cookie, error, &reply);
		if let Err(e) = sent {
			// The connection is broken; keep taking jobs so the reader is never stuck on a full queue.
			write_error.lock().unwrap().get_or_insert(e);
			continue;
		}

		if tracing {
			if let Some(block) = block {
				let replied = now_ns(); // B6: the reply has been written to the kernel
				// After B6, so the count is in no metric. It holds up this worker's next request a
				// little (about as long as packing the block in the length format).
				let counted = if request.command == CMD_READ { &reply } else { &block };
				let j_count = if count_j {
					counted.iter().filter(|&&b| b == b'J').count() as u32
				} else {
					trace::NOT_COUNTED
				};
				trace::bridge_record(BridgeRecord {
					cookie: request.cookie,
					offset: request.offset,
					b: [
						received,
						call.request_id_start,
						call.call_sent,
						call.heartbeat_sent,
						call.result_received,
						call.ack_sent,
						replied,
					],
					req_id: call.req_id,
					length: request.length,
					heartbeats: call.heartbeats,
					error: error as u16,
					op: request.command as u8,
					pack_ns: call.pack_ns,
					unpack_ns: call.unpack_ns,
					call_bytes: call.call_bytes,
					reply_bytes: call.reply_bytes,
					j_count,
				});
			}
		}
	}
}

// Simple reply: magic, error (0 = success), the request's cookie, then the data for a successful read.
fn simple_reply(stream: &mut TcpStream, cookie: u64, error: u32, data: &[u8]) -> io::Result<()> {
	let mut reply = Vec::with_capacity(16 + data.len());
	reply.extend_from_slice(&SIMPLE_REPLY_MAGIC.to_be_bytes());
	reply.extend_from_slice(&error.to_be_bytes());
	reply.extend_from_slice(&cookie.to_be_bytes());
	reply.extend_from_slice(data);
	stream.write_all(&reply)
}

// ---- NBD commands -> RPC calls ----
// Each returns the NBD error code to send back if it fails.

// Checks that offset..offset + length is inside the disk and not too big for one call,
// and returns them as the i32s the RPC functions take.
fn rpc_range(request: &Request, past_end: u32) -> Result<(i32, i32), u32> {
	if request.length > MAX_REQUEST {
		return Err(EINVAL);
	}
	let end = request.offset.checked_add(request.length as u64).ok_or(past_end)?;
	if end > DISK_SIZE {
		return Err(past_end);
	}
	// Both fit: DISK_SIZE (256 MiB) is far below i32::MAX.
	Ok((request.offset as i32, request.length as i32))
}

// trace, if given, gets the RPC call's timestamps.
fn nbd_read(client: &mut RpcClient, request: &Request, trace: Option<&mut CallTrace>) -> Result<Box<[u8]>, u32> {
	let (offset, length) = rpc_range(request, EINVAL)?;
	let mut bytes: Box<[u8]> = Box::new([]);
	client.call_traced("read", (offset, length), &mut bytes, trace).map_err(|e| rpc_failed("read", e))?;
	// The kernel expects exactly length bytes back.
	if bytes.len() != length as usize {
		eprintln!("warning: read({offset}, {length}) returned {} bytes", bytes.len());
		return Err(EIO);
	}
	Ok(bytes)
}

fn nbd_write(client: &mut RpcClient, request: &Request, data: &[u8], trace: Option<&mut CallTrace>) -> Result<(), u32> {
	// ENOSPC for a write past the end, as the protocol asks.
	let (offset, length) = rpc_range(request, ENOSPC)?;
	let mut written = 0i32;
	client.call_traced("write", (offset, data), &mut written, trace).map_err(|e| rpc_failed("write", e))?;
	if written != length {
		eprintln!("warning: write({offset}, {length} bytes) wrote {written}");
		return Err(EIO);
	}
	Ok(())
}

fn nbd_flush(client: &mut RpcClient, trace: Option<&mut CallTrace>) -> Result<(), u32> {
	let mut status = 0i32;
	client.call_traced("flush", (), &mut status, trace).map_err(|e| rpc_failed("flush", e))?;
	if status != 0 {
		eprintln!("warning: flush returned status {status}");
		return Err(EIO);
	}
	Ok(())
}

// Any RPC failure becomes an I/O error for the kernel.
fn rpc_failed(name: &str, e: RpcError) -> u32 {
	eprintln!("warning: RPC {name} failed: {e:?}");
	EIO
}

// ---- Reading numbers off the wire ----

fn read_u32(stream: &mut TcpStream) -> io::Result<u32> {
	let mut bytes = [0u8; 4];
	stream.read_exact(&mut bytes)?;
	Ok(u32::from_be_bytes(bytes))
}

fn read_u64(stream: &mut TcpStream) -> io::Result<u64> {
	let mut bytes = [0u8; 8];
	stream.read_exact(&mut bytes)?;
	Ok(u64::from_be_bytes(bytes))
}

fn invalid(message: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}
