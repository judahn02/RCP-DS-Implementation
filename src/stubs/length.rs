// The length format, the default: each parameter is a 5-byte header, then its data.
//
//   ┌──────┬─────────────────┬──────────────┐
//   │ type │ length          │ data         │   one after another, for each parameter
//   │ 1 B  │ 4 B, big-endian │ length bytes │
//   └──────┴─────────────────┴──────────────┘
//
// Types: 1 i32 (length 4), 2 u8[], 3 i32[], 4 f64[], 5 char[] (UTF-8). length counts the data's
// bytes, not its elements. Data is copied as it is, so a block of bytes is one copy, not a scan.
// Unpacking checks every length against the bytes that are left, so a bad length is an error,
// never a read past the end.

use super::{PackError, Param, decode_array};

const I32: u8 = 1;
const U8S: u8 = 2;
const I32S: u8 = 3;
const F64S: u8 = 4;
const CHARS: u8 = 5;
const HEADER: usize = 5;

// The type byte and the data's length in bytes.
fn header(param: &Param) -> (u8, usize) {
    match param {
        Param::I32(_) => (I32, 4),
        Param::U8s(v) => (U8S, v.len()),
        Param::I32s(v) => (I32S, v.len() * 4),
        Param::F64s(v) => (F64S, v.len() * 8),
        Param::Chars(v) => (CHARS, v.len()),
    }
}

// A length as it goes on the wire, or PackError if it doesn't fit in 4 bytes.
fn length_field(len: usize) -> Result<[u8; 4], PackError> {
    u32::try_from(len).map(u32::to_be_bytes).map_err(|_| PackError)
}

// Appends params to out, reserving the exact size first so the buffer is never regrown.
pub(super) fn pack_into(out: &mut Vec<u8>, params: &[Param]) -> Result<(), PackError> {
    out.reserve_exact(params.iter().map(|p| HEADER + header(p).1).sum());
    for param in params {
        let (kind, len) = header(param);
        out.push(kind);
        out.extend_from_slice(&length_field(len)?);
        match param {
            Param::I32(v) => out.extend_from_slice(&v.to_be_bytes()),
            Param::U8s(v) => out.extend_from_slice(v),
            Param::I32s(v) => v.iter().for_each(|x| out.extend_from_slice(&x.to_be_bytes())),
            Param::F64s(v) => v.iter().for_each(|x| out.extend_from_slice(&x.to_be_bytes())),
            Param::Chars(v) => out.extend_from_slice(v.as_bytes()),
        }
    }
    Ok(())
}

// Returns None if the bytes don't follow the format.
pub(super) fn unpack(mut bytes: &[u8]) -> Option<Box<[Param]>> {
    let mut params = Vec::new();
    while !bytes.is_empty() {
        let header: &[u8; HEADER] = bytes.get(..HEADER)?.try_into().ok()?;
        let len = u32::from_be_bytes(header[1..].try_into().ok()?) as usize;
        // get() returns None when the length runs past the end of the message.
        let data = bytes.get(HEADER..HEADER + len)?;
        params.push(decode(header[0], data)?);
        bytes = &bytes[HEADER + len..];
    }
    Some(params.into_boxed_slice())
}

fn decode(kind: u8, data: &[u8]) -> Option<Param> {
    match kind {
        I32 => Some(Param::I32(i32::from_be_bytes(data.try_into().ok()?))),
        U8S => Some(Param::U8s(data.into())),
        I32S => Some(Param::I32s(decode_array(data, i32::from_be_bytes)?)),
        F64S => Some(Param::F64s(decode_array(data, f64::from_be_bytes)?)),
        // Rejects bytes that aren't valid UTF-8.
        CHARS => Some(Param::Chars(std::str::from_utf8(data).ok()?.into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(params: &[Param]) -> Vec<u8> {
        let mut out = Vec::new();
        pack_into(&mut out, params).unwrap();
        out
    }

    #[test]
    fn bytes_on_the_wire() {
        let call = [Param::U8s(b"write".as_slice().into()), Param::I32(258), Param::U8s(b"J".as_slice().into())];
        let expected: &[u8] = &[
            2, 0, 0, 0, 5, b'w', b'r', b'i', b't', b'e', // u8[] "write"
            1, 0, 0, 0, 4, 0, 0, 1, 2, // i32 258, big-endian
            2, 0, 0, 0, 1, b'J', // u8[] "J": no escaping
        ];
        assert_eq!(pack(&call), expected);
        assert_eq!(pack(&[Param::I32s(vec![1, -1].into())]), [3, 0, 0, 0, 8, 0, 0, 0, 1, 255, 255, 255, 255]);
        assert_eq!(pack(&[]), []);
    }

    #[test]
    fn packs_into_the_exact_size() {
        let mut out = vec![9];
        pack_into(&mut out, &[Param::U8s(vec![1; 1000].into()), Param::F64s(vec![0.5; 10].into())]).unwrap();
        assert_eq!(out.len(), 1 + 5 + 1000 + 5 + 80);
        assert_eq!(out.capacity(), out.len());
    }

    #[test]
    fn lengths_over_4_gib_are_refused() {
        assert_eq!(length_field(u32::MAX as usize).unwrap(), [255; 4]);
        assert!(length_field(u32::MAX as usize + 1).is_err());
    }

    #[test]
    fn malformed_messages_are_refused() {
        let bad: &[&[u8]] = &[
            &[2],                            // header cut short
            &[2, 0, 0, 0],                   // header cut short
            &[2, 0, 0, 0, 3, b'a', b'b'],    // length past the end
            &[2, 255, 255, 255, 255, 0],     // length far past the end
            &[9, 0, 0, 0, 0],                // unknown type
            &[0, 0, 0, 0, 0],                // unknown type
            &[1, 0, 0, 0, 3, 0, 0, 1],       // i32 that isn't 4 bytes
            &[3, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0], // i32[] with leftover bytes
            &[4, 0, 0, 0, 4, 0, 0, 0, 0],    // f64[] with leftover bytes
            &[5, 0, 0, 0, 2, 0xC3, 0x28],    // char[] that isn't UTF-8
            &[2, 0, 0, 0, 0, 7],             // a good parameter, then a cut-short one
        ];
        for bytes in bad {
            assert_eq!(unpack(bytes), None, "{bytes:?}");
        }
    }
}
