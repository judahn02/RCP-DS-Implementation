// The escape format, the first one: parameters separated by escape sequences, with J as the
// escape byte. Built with --features escape (see stubs.rs).
//
//   JJ          -> a literal J byte
//   J[          -> ends a type tag; the parameter's data follows
//   J]          -> starts the next parameter
//
//   i32J[<data>J]f64[]J[<data>...
//
// Every byte of every value is checked for J, and the length of each value comes from where its
// J] (or the end of the message) falls.

use super::{PackError, Param, decode_array};

const ESC: u8 = b'J';

fn tag(param: &Param) -> &'static [u8] {
    match param {
        Param::I32(_) => b"i32",
        Param::U8s(_) => b"u8[]",
        Param::I32s(_) => b"i32[]",
        Param::F64s(_) => b"f64[]",
        Param::Chars(_) => b"char[]",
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

// Appends params to out. Never fails: escaped values have no length field to overflow.
pub(super) fn pack_into(out: &mut Vec<u8>, params: &[Param]) -> Result<(), PackError> {
    for (i, param) in params.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(b"J]");
        }
        push_escaped(out, tag(param));
        out.extend_from_slice(b"J[");
        match param {
            Param::I32(v) => push_escaped(out, &v.to_be_bytes()),
            Param::U8s(v) => push_escaped(out, v),
            Param::I32s(v) => v.iter().for_each(|x| push_escaped(out, &x.to_be_bytes())),
            Param::F64s(v) => v.iter().for_each(|x| push_escaped(out, &x.to_be_bytes())),
            Param::Chars(v) => push_escaped(out, v.as_bytes()),
        }
    }
    Ok(())
}

// Returns None if the bytes don't follow the format.
pub(super) fn unpack(bytes: &[u8]) -> Option<Box<[Param]>> {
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
