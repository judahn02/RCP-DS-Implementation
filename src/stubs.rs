// Packs RPC parameters into bytes and back, standard library only.
//
// Message format, with J as the escape byte:
//   JJ          -> a literal J byte
//   J[          -> ends a type tag; the parameter's data follows
//   J]          -> starts the next parameter
//
//   i32J[<data>J]f64[]J[<data>...
//
// Numbers are sent big-endian. Arrays are 1-D: their elements are back to back,
// so the length comes from the size of the data.
// Text (protocol type "char") is sent as UTF-8 bytes, so a char may take 1 to 4 bytes.


// This will have dedicated converting and expectation of structure, for now its inspired by
// pickling and escape keys. 

use std::io::{self, Read, Write};
use std::net::TcpStream;

const ESC: u8 = b'J';

#[derive(Debug, PartialEq)]
pub enum Param {
    I32(i32),
    U8s(Box<[u8]>),
    I32s(Box<[i32]>),
    F64s(Box<[f64]>),
    // Protocol "char" array. Kept as UTF-8 text, not Rust's 4-byte char.
    Chars(Box<str>),
}

impl Param {
    fn tag(&self) -> &'static [u8] {
        match self {
            Param::I32(_) => b"i32",
            Param::U8s(_) => b"u8[]",
            Param::I32s(_) => b"i32[]",
            Param::F64s(_) => b"f64[]",
            Param::Chars(_) => b"char[]",
        }
    }
}

// Writes bytes to out, doubling every J.
fn push_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        if b == ESC {
            out.push(ESC);
        }
        out.push(b);
    }
}

pub fn pack(params: &[Param]) -> Box<[u8]> {
    let mut out = Vec::new();
    for (i, param) in params.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b"J]");
        }
        push_escaped(&mut out, param.tag());
        out.extend_from_slice(b"J[");
        match param {
            Param::I32(v) => push_escaped(&mut out, &v.to_be_bytes()),
            Param::U8s(v) => push_escaped(&mut out, v),
            Param::I32s(v) => v.iter().for_each(|x| push_escaped(&mut out, &x.to_be_bytes())),
            Param::F64s(v) => v.iter().for_each(|x| push_escaped(&mut out, &x.to_be_bytes())),
            Param::Chars(v) => push_escaped(&mut out, v.as_bytes()),
        }
    }
    out.into_boxed_slice()
}

// Returns None if the bytes don't follow the format.
pub fn unpack(bytes: &[u8]) -> Option<Box<[Param]>> {
    let mut params = Vec::new();
    if bytes.is_empty() {
        return Some(params.into_boxed_slice());
    }

    let mut tag = Vec::new();
    let mut data = Vec::new();
    let mut in_tag = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b != ESC {
            if in_tag { tag.push(b) } else { data.push(b) }
            i += 1;
            continue;
        }
        match *bytes.get(i + 1)? {
            ESC => if in_tag { tag.push(ESC) } else { data.push(ESC) },
            b'[' if in_tag => in_tag = false,
            b']' if !in_tag => {
                params.push(decode(&tag, &data)?);
                tag.clear();
                data.clear();
                in_tag = true;
            }
            _ => return None,
        }
        i += 2;
    }
    if in_tag {
        return None;
    }
    params.push(decode(&tag, &data)?);
    Some(params.into_boxed_slice())
}

fn decode(tag: &[u8], data: &[u8]) -> Option<Param> {
    match tag {
        b"i32" => Some(Param::I32(i32::from_be_bytes(data.try_into().ok()?))),
        b"u8[]" => Some(Param::U8s(data.into())),
        b"i32[]" => Some(Param::I32s(decode_array(data, i32::from_be_bytes)?)),
        b"f64[]" => Some(Param::F64s(decode_array(data, f64::from_be_bytes)?)),
        // Rejects bytes that aren't valid UTF-8.
        b"char[]" => Some(Param::Chars(std::str::from_utf8(data).ok()?.into())),
        _ => None,
    }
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

// ---- Sending over TCP ----
// Every message, both directions: a 4-byte big-endian length, then that many bytes.
// Reply bodies start with one of these status bytes.
pub const STATUS_OK: u8 = 0;
pub const STATUS_ERROR: u8 = 1;
pub const STATUS_ACCEPTED: u8 = 2;
pub const STATUS_IN_PROGRESS: u8 = 3;
pub const STATUS_FAILED: u8 = 4;

// Messages longer than this are rejected, so a bad length can't make the reader allocate huge buffers.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

// Reads one length-prefixed message. None means the other side closed before sending one.
pub fn read_frame(stream: &mut TcpStream) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match stream.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(Some(body))
}

// Writes one length-prefixed message. Length and body go out in one write, so they travel together.
pub fn write_frame(stream: &mut TcpStream, body: &[u8]) -> io::Result<()> {
    stream.write_all(&[&(body.len() as u32).to_be_bytes()[..], body].concat())
}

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
