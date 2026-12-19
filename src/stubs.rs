// Packs RPC parameters into bytes and back, standard library only.
//
// Two wire formats, picked at build time like the transport (see transport.rs):
//   length (default): each parameter is a type byte, a 4-byte length, then its data
//                     (src/stubs/length.rs)
//   escape (--features escape): the first format, with J as an escape byte (src/stubs/escape.rs)
// Both ends must be built with the same one. Both are compiled for the tests.
//
// In both, numbers are sent big-endian, arrays are 1-D with their elements back to back, and text
// (protocol type "char") is sent as UTF-8 bytes, so a char may take 1 to 4 bytes.

#[cfg(any(feature = "escape", test))]
mod escape;
#[cfg(any(not(feature = "escape"), test))]
mod length;
#[cfg(feature = "escape")]
use escape as format;
#[cfg(not(feature = "escape"))]
use length as format;

#[derive(Debug, PartialEq)]
pub enum Param {
    I32(i32),
    U8s(Box<[u8]>),
    I32s(Box<[i32]>),
    F64s(Box<[f64]>),
    // Protocol "char" array. Kept as UTF-8 text, not Rust's 4-byte char.
    Chars(Box<str>),
}

// pack's error: a parameter is too big for the format. The length format's lengths are 4 bytes,
// so a parameter's data can be at most 4 GiB - 1 (the transports cap a whole message at 64 MiB).
#[derive(Debug)]
pub struct PackError;

// Which format this build uses, for the trace file header: 0 = escape, 1 = length.
pub const ENCODING: u8 = if cfg!(feature = "escape") { 0 } else { 1 };

pub fn pack(params: &[Param]) -> Result<Box<[u8]>, PackError> {
    let mut out = Vec::new();
    format::pack_into(&mut out, params)?;
    Ok(out.into_boxed_slice())
}

// A reply with results: STATUS_OK, then pack(results), built in one buffer.
pub fn pack_reply(results: &[Param]) -> Result<Vec<u8>, PackError> {
    let mut out = vec![STATUS_OK];
    format::pack_into(&mut out, results)?;
    Ok(out)
}

// Returns None if the bytes don't follow the format.
pub fn unpack(bytes: &[u8]) -> Option<Box<[Param]>> {
    format::unpack(bytes)
}

// Splits data into W-byte elements; fails if there are leftover bytes.
fn decode_array<const W: usize, T>(data: &[u8], from_bytes: fn([u8; W]) -> T) -> Option<Box<[T]>> {
    let chunks = data.chunks_exact(W);
    if !chunks.remainder().is_empty() {
        return None;
    }
    // Each chunk is exactly W bytes, so try_into() can't fail.
    Some(chunks.map(|c| from_bytes(c.try_into().unwrap())).collect())
}

// ---- Reply status ----
// Reply bodies start with one of these status bytes.
pub const STATUS_OK: u8 = 0;
pub const STATUS_ERROR: u8 = 1;
// TCP only: under UDP the last call ack means accepted, and tcp2 sends no separate acceptance.
#[cfg_attr(any(feature = "udp", feature = "tcp2"), allow(dead_code))]
pub const STATUS_ACCEPTED: u8 = 2;
#[cfg_attr(feature = "tcp2", allow(dead_code))] // tcp2 has no heartbeats to answer
pub const STATUS_IN_PROGRESS: u8 = 3;
pub const STATUS_FAILED: u8 = 4;
// UDP heartbeat answers (udp_design.md section 3).
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
pub const STATUS_QUEUED: u8 = 5; // waiting for a free worker
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
pub const STATUS_READY: u8 = 6; // a worker is waiting for the call on the port given with it

// ---- Turning Rust values into Params and back (used by the client's call()) ----

// Element types that can travel as a 1-D array.
pub trait Element: Copy {
    fn array_param(values: &[Self]) -> Param;
    fn from_param(param: &Param) -> Option<&[Self]>;
}

impl Element for u8 {
    fn array_param(values: &[Self]) -> Param { Param::U8s(values.into()) }
    fn from_param(param: &Param) -> Option<&[Self]> {
        if let Param::U8s(v) = param { Some(v) } else { None }
    }
}

impl Element for i32 {
    fn array_param(values: &[Self]) -> Param { Param::I32s(values.into()) }
    fn from_param(param: &Param) -> Option<&[Self]> {
        if let Param::I32s(v) = param { Some(v) } else { None }
    }
}

impl Element for f64 {
    fn array_param(values: &[Self]) -> Param { Param::F64s(values.into()) }
    fn from_param(param: &Param) -> Option<&[Self]> {
        if let Param::F64s(v) = param { Some(v) } else { None }
    }
}

// One argument: an i32, a 1-D array of an Element type, or text.
pub trait ToParam {
    fn to_param(&self) -> Param;
}

impl ToParam for i32 {
    fn to_param(&self) -> Param { Param::I32(*self) }
}

impl<T: Element> ToParam for [T] {
    fn to_param(&self) -> Param { T::array_param(self) }
}

impl<T: Element, const N: usize> ToParam for [T; N] {
    fn to_param(&self) -> Param { T::array_param(self) }
}

impl ToParam for str {
    fn to_param(&self) -> Param { Param::Chars(self.into()) }
}

impl ToParam for String {
    fn to_param(&self) -> Param { Param::Chars(self.as_str().into()) }
}

impl<T: ToParam + ?Sized> ToParam for &T {
    fn to_param(&self) -> Param { (**self).to_param() }
}

// An argument list: a tuple of 0 to 3 arguments, like (), (&data,) or (&mat_a, &mat_b, 4).
pub trait ToParams {
    fn to_params(&self) -> Vec<Param>;
}

// No arguments, for functions like flush and info.
impl ToParams for () {
    fn to_params(&self) -> Vec<Param> { Vec::new() }
}

impl<A: ToParam> ToParams for (A,) {
    fn to_params(&self) -> Vec<Param> { vec![self.0.to_param()] }
}

impl<A: ToParam, B: ToParam> ToParams for (A, B) {
    fn to_params(&self) -> Vec<Param> { vec![self.0.to_param(), self.1.to_param()] }
}

impl<A: ToParam, B: ToParam, C: ToParam> ToParams for (A, B, C) {
    fn to_params(&self) -> Vec<Param> { vec![self.0.to_param(), self.1.to_param(), self.2.to_param()] }
}

// Where a call's single result is written. Returns false if the result doesn't fit.
pub trait FromResult {
    fn write_from(&mut self, results: &[Param]) -> bool;
}

// A fixed array only accepts a result of exactly its length.
impl<T: Element, const N: usize> FromResult for [T; N] {
    fn write_from(&mut self, results: &[Param]) -> bool {
        match results {
            [param] => match T::from_param(param) {
                Some(values) if values.len() == N => {
                    self.copy_from_slice(values);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }
}

impl<T: Element> FromResult for Box<[T]> {
    fn write_from(&mut self, results: &[Param]) -> bool {
        match results {
            [param] => match T::from_param(param) {
                Some(values) => {
                    *self = values.into();
                    true
                }
                None => false,
            },
            _ => false,
        }
    }
}

// Text results, like info's JSON.
impl FromResult for String {
    fn write_from(&mut self, results: &[Param]) -> bool {
        match results {
            [Param::Chars(v)] => {
                *self = v.as_ref().into();
                true
            }
            _ => false,
        }
    }
}

impl FromResult for i32 {
    fn write_from(&mut self, results: &[Param]) -> bool {
        match results {
            [Param::I32(v)] => {
                *self = *v;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Param, PackError, escape, length};

    type Pack = fn(&mut Vec<u8>, &[Param]) -> Result<(), PackError>;
    type Unpack = fn(&[u8]) -> Option<Box<[Param]>>;
    const FORMATS: [(&str, Pack, Unpack); 2] =
        [("escape", escape::pack_into, escape::unpack), ("length", length::pack_into, length::unpack)];

    fn packed(pack: Pack, params: &[Param]) -> Vec<u8> {
        let mut out = Vec::new();
        pack(&mut out, params).unwrap();
        out
    }

    // Calls like the ones the bridge and the server send, with J bytes and empty values in them.
    fn samples() -> Vec<Vec<Param>> {
        vec![
            vec![],
            vec![Param::U8s(b"flush".as_slice().into())],
            vec![
                Param::U8s(b"write".as_slice().into()),
                Param::I32(0x4A4A_4A4A), // "JJJJ"
                Param::U8s((0..=255u8).cycle().take(5000).collect()),
            ],
            vec![Param::U8s(Box::new([])), Param::I32(-1), Param::U8s(b"J[J]JJ".as_slice().into())],
            vec![Param::I32s(vec![0, -7, i32::MAX, i32::MIN, 0x4A].into()), Param::I32s(Box::new([]))],
            vec![Param::F64s(vec![0.0, -1.5, f64::INFINITY, 1e-300].into()), Param::F64s(Box::new([]))],
            vec![Param::Chars("héllo, wörld J ✓".into()), Param::Chars("".into())],
        ]
    }

    #[test]
    fn both_formats_round_trip() {
        for (name, pack, unpack) in FORMATS {
            for params in samples() {
                let bytes = packed(pack, &params);
                assert_eq!(unpack(&bytes).as_deref(), Some(&params[..]), "{name}: {params:?}");
            }
        }
    }

    #[test]
    fn nan_keeps_its_bits() {
        let nan = f64::from_bits(0x7FF8_0000_DEAD_BEEF);
        for (name, pack, unpack) in FORMATS {
            let bytes = packed(pack, &[Param::F64s(vec![nan].into())]);
            match unpack(&bytes).as_deref() {
                Some([Param::F64s(v)]) => assert_eq!(v[0].to_bits(), nan.to_bits(), "{name}"),
                other => panic!("{name}: {other:?}"),
            }
        }
    }

    #[test]
    fn pack_reply_puts_the_status_first() {
        let results = [Param::I32(5)];
        let reply = super::pack_reply(&results).unwrap();
        assert_eq!(reply[0], super::STATUS_OK);
        assert_eq!(&reply[1..], &*super::pack(&results).unwrap());
    }

    // Timing, not a check: cargo test --release pack_timing -- --ignored --nocapture
    #[test]
    #[ignore]
    fn pack_timing() {
        use std::time::Instant;
        let data: Box<[u8]> = (0..1 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let call = [Param::U8s(b"write".as_slice().into()), Param::I32(0), Param::U8s(data)];
        for (name, pack, unpack) in FORMATS {
            let runs = 50;
            let start = Instant::now();
            for _ in 0..runs {
                std::hint::black_box(packed(pack, std::hint::black_box(&call)));
            }
            let pack_us = start.elapsed().as_secs_f64() * 1e6 / runs as f64;
            let bytes = packed(pack, &call);
            let start = Instant::now();
            for _ in 0..runs {
                std::hint::black_box(unpack(std::hint::black_box(&bytes)));
            }
            let unpack_us = start.elapsed().as_secs_f64() * 1e6 / runs as f64;
            println!("{name}: 1 MiB write call: pack {pack_us:.0} us, unpack {unpack_us:.0} us, {} bytes", bytes.len());
        }
    }

    // The bytes each format adds on top of the values' own bytes. Length: 5 per value, whatever is in
    // it. Escape: each value's type name, then J[; J] between values; and every J inside a value
    // doubled, so it depends on the data.
    #[test]
    fn overhead_per_format() {
        let call = [
            Param::U8s(b"write".as_slice().into()),
            Param::I32(7),
            Param::U8s(b"aJbJJc".as_slice().into()), // 3 J bytes
        ];
        let values = 5 + 4 + 6;
        assert_eq!(packed(length::pack_into, &call).len(), values + 3 * 5);
        // "u8[]J[" + "i32J[" + "u8[]J[", two "J]", one extra byte per J
        assert_eq!(packed(escape::pack_into, &call).len(), values + (6 + 5 + 6) + 2 * 2 + 3);
    }

    // Sizes, not a check: cargo test --release pack_size -- --ignored --nocapture
    // The read and write messages the bridge and the server send, packed in both formats, for every
    // I/O size fio picks (4 KiB to 1 MiB in 4 KiB steps, each once, so the average is the average of
    // a uniform pick, as with norandommap). The transport's own framing is the same for both
    // formats, so it's left out.
    #[test]
    #[ignore]
    fn pack_size() {
        // A small fixed-seed generator (xorshift64), so every run gives the same numbers.
        struct Xorshift(u64);
        impl Xorshift {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn bytes(&mut self, n: usize) -> Box<[u8]> {
                (0..n).map(|_| (self.next() >> 56) as u8).collect()
            }
        }
        let mut rng = Xorshift(0x9E37_79B9_7F4A_7C15);
        const ID: i32 = 123_456; // a request ID with no J byte
        // What's inside each block: fio's default (random bytes; about 1 in 256 is a J), blocks never
        // written (zeros), and the worst case for escape (every byte a J).
        type Fill = fn(&mut Xorshift, usize) -> Box<[u8]>;
        let fills: [(&str, Fill); 3] = [
            ("random", |r, n| r.bytes(n)),
            ("zeros", |_, n| vec![0; n].into()),
            ("all J", |_, n| vec![b'J'; n].into()),
        ];
        let sizes: Vec<usize> = (1..=256).map(|k| k * 4096).collect();
        let mean_size = sizes.iter().sum::<usize>() as f64 / sizes.len() as f64;
        println!("each message's size, averaged over {} I/O sizes from 4 KiB to 1 MiB (mean {:.0} KiB)",
            sizes.len(), mean_size / 1024.0);
        println!("  {:<8} {:<12} {:>12} {:>12} {:>9} {:>12} {:>9} {:>14}",
            "data", "message", "values B", "escape B", "extra", "length B", "extra", "escape-length");
        let row = |data: &str, message: &str, values: f64, esc: f64, len: f64| {
            println!("  {data:<8} {message:<12} {values:>12.1} {esc:>12.1} {:>8.3}% {len:>12.1} {:>8.4}% {:>11.1} B",
                (esc - values) / values * 100.0, (len - values) / values * 100.0, esc - len);
        };
        for (data, fill) in fills {
            // [values, escape, length] summed over the sizes, for the write call and the read reply
            let (mut write, mut reply) = ([0usize; 3], [0usize; 3]);
            for &n in &sizes {
                let block = fill(&mut rng, n);
                // An offset in the 256 MiB disk, 4 KiB aligned, as the bridge sends it.
                let offset = ((rng.next() % (65536 - 256)) * 4096) as i32;
                // TCP and UDP send the name, the request ID, then the arguments (tcp2 has no ID).
                let call = [Param::U8s(b"write".as_slice().into()), Param::I32(ID), Param::I32(offset), Param::U8s(block.clone())];
                write[0] += 5 + 4 + 4 + n;
                write[1] += packed(escape::pack_into, &call).len();
                write[2] += packed(length::pack_into, &call).len();
                // A read's reply: the status byte, then the block.
                let results = [Param::U8s(block)];
                reply[0] += 1 + n;
                reply[1] += 1 + packed(escape::pack_into, &results).len();
                reply[2] += 1 + packed(length::pack_into, &results).len();
            }
            let avg = |s: [usize; 3]| s.map(|x| x as f64 / sizes.len() as f64);
            let [v, e, l] = avg(write);
            row(data, "write call", v, e, l);
            let [v, e, l] = avg(reply);
            row(data, "read reply", v, e, l);
        }
        // The small messages: the same size whatever the I/O size (numbers without a J byte).
        let small: [(&str, usize, Vec<Param>, bool); 7] = [
            ("read call", 4 + 4 + 4 + 4, vec![Param::U8s(b"read".as_slice().into()), Param::I32(ID), Param::I32(4096), Param::I32(65536)], false),
            ("write reply", 1 + 4, vec![Param::I32(65536)], true),
            ("flush call", 5, vec![Param::U8s(b"flush".as_slice().into())], false),
            ("flush reply", 1 + 4, vec![Param::I32(0)], true),
            // TCP only: getting a request ID, then a heartbeat per wait and the ack.
            ("request_id", 10, vec![Param::U8s(b"request_id".as_slice().into())], false),
            ("heartbeat", 9 + 4, vec![Param::U8s(b"heartbeat".as_slice().into()), Param::I32(ID)], false),
            ("ack", 3 + 4, vec![Param::U8s(b"ack".as_slice().into()), Param::I32(ID)], false),
        ];
        for (message, values, params, is_reply) in small {
            let status = usize::from(is_reply);
            let esc = (status + packed(escape::pack_into, &params).len()) as f64;
            let len = (status + packed(length::pack_into, &params).len()) as f64;
            row("-", message, values as f64, esc, len);
        }
    }

    #[test]
    fn neither_format_reads_the_other() {
        let params = [Param::U8s(b"write".as_slice().into()), Param::I32(3)];
        assert_eq!(length::unpack(&packed(escape::pack_into, &params)), None);
        assert_eq!(escape::unpack(&packed(length::pack_into, &params)), None);
    }
}
