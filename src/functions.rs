// The functions the server provides. The client also runs them locally to check the server's answers.

use crate::shared_state::{DATA_PATH, SharedState};

// SHA-256 over bytes; returns the digest as 64 lowercase hex characters.
pub fn hash_compute(data: &[u8]) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(data);
    let mut hex = [0u8; 64];
    for (i, byte) in digest.iter().enumerate() {
        hex[2 * i] = HEX[(byte >> 4) as usize];
        hex[2 * i + 1] = HEX[(byte & 0x0f) as usize];
    }
    hex
}

// Ascending sort; equal values may be reordered (not stable).
pub fn sorted_array(array: &[i32]) -> Box<[i32]> {
    let mut sorted: Box<[i32]> = array.into();
    sorted.sort_unstable();
    sorted
}

// Multiplies two n x n matrices stored row-major in 1-D arrays: element (row, col) is at row * n + col.
// Both inputs must hold exactly n * n values.
pub fn matrix_multiply(mat_a: &[f64], mat_b: &[f64], n: usize) -> Box<[f64]> {
    let mut result = vec![0.0; n * n];
    // i-k-j order walks both b and result along rows, which is kinder to the cache than i-j-k.
    for i in 0..n {
        for k in 0..n {
            let a_ik = mat_a[i * n + k];
            for j in 0..n {
                result[i * n + j] += a_ik * mat_b[k * n + j];
            }
        }
    }
    result.into_boxed_slice()
}

// ---- File functions ----
// They work on the server's in-memory copy of data.txt (see shared_state.rs), which every
// worker thread shares; SharedState does the locking. Only flush puts changes on the disk.
// Each returns None when it fails; the server then sends FAILED to the client.

// protocol: read(int, int) -> byte[*]
// read(offset, length): length bytes starting at byte offset. Bytes past the end of the data
// come back as zeros, like never-written blocks of a disk.
// Fails on a negative offset or length, or a range that runs past MAX_DATA_SIZE (256 MiB).
pub fn read(state: &mut SharedState, offset: i32, length: i32) -> Option<Box<[u8]>> {
    // try_from fails for negative numbers, which can't be a position or a size.
    let offset = usize::try_from(offset).ok()?;
    let length = usize::try_from(length).ok()?;
    state.read_data(offset, length)
}

// protocol: write(int, byte[*]) -> int
// write(offset, data): puts data at byte offset, overwriting what's there and growing the
// data if needed (a gap past the end is filled with zero bytes). Returns the bytes written.
// Fails on a negative offset, or if the data would grow past MAX_DATA_SIZE.
pub fn write(state: &mut SharedState, offset: i32, data: &[u8]) -> Option<i32> {
    let offset = usize::try_from(offset).ok()?;
    let written = state.write_data(offset, data)?;
    i32::try_from(written).ok()
}

// protocol: flush() -> int
// Saves the in-memory data to data.txt and waits until the disk has it.
// Returns 0 when the file is up to date, including when there was nothing new to save.
// Fails if the file can't be written; the changes then stay in memory for the next flush.
pub fn flush(state: &mut SharedState) -> Option<i32> {
    match state.flush_to_disk() {
        Ok(_) => Some(0),
        Err(e) => {
            eprintln!("warning: flush: could not write {DATA_PATH}: {e}");
            None
        }
    }
}

// protocol: info() -> char[*], the file's metadata as JSON text.
// {"file_size": N, "needs_flush": B}
//   N: the size of the data in bytes, unsaved changes included.
//   B: true if there are changes a flush hasn't saved to data.txt yet, else false.
pub fn info(state: &mut SharedState) -> Option<String> {
    Some(format!(
        "{{\"file_size\": {}, \"needs_flush\": {}}}",
        state.data_size(),
        state.needs_flush(), // a bool prints as true or false, which is valid JSON as is
    ))
}

// SHA-256 round constants (FIPS 180-4, section 4.2.2).
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

// SHA-256 initial hash values (FIPS 180-4, section 5.3.3).
const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    // Padding: a 1 bit, zeros until 8 bytes short of a 64-byte block, then the length in bits.
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let mut h = H0;
    for block in message.chunks_exact(64) {
        // Message schedule: the block's 16 words, extended to 64.
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        // 64 rounds of compression. All additions wrap around at 2^32, like unsigned ints in C.
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (value, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *value = value.wrapping_add(add);
        }
    }

    let mut digest = [0u8; 32];
    for (bytes, value) in digest.chunks_exact_mut(4).zip(h) {
        bytes.copy_from_slice(&value.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod bounds_tests {
    use super::{read, write};
    use crate::shared_state::{DATA_PATH, MAX_DATA_SIZE, SharedState};
    use std::fs;

    // The numbers come off the wire as i32. Negative ones, and ranges that end past the store, are
    // refused before the store is touched: the data and the file stay as they were.
    // (0, i32::MAX) would need a 2 GiB buffer: it's refused before one is made.
    #[test]
    fn requests_outside_the_store_are_refused() {
        let dir = std::env::temp_dir().join(format!("rcp_functions_bounds_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut state = SharedState::open(&dir).unwrap();
        assert_eq!(write(&mut state, 0, b"hello"), Some(5));
        state.flush_to_disk().unwrap();

        let max = MAX_DATA_SIZE as i32;
        for (offset, length) in [(-1, 10), (0, -1), (i32::MIN, 1), (1, i32::MIN), (max, 1), (max - 1, 2),
                                 (i32::MAX, 1), (0, i32::MAX)] {
            assert_eq!(read(&mut state, offset, length), None, "read({offset}, {length})");
        }
        for (offset, data) in [(-1, &b"x"[..]), (i32::MIN, b"x"), (max, b"x"), (max - 1, b"xy"), (i32::MAX, b"x")] {
            assert_eq!(write(&mut state, offset, data), None, "write({offset}, {} bytes)", data.len());
        }
        // Inside the store, up to its last byte, is fine.
        assert_eq!(read(&mut state, max - 2, 2).as_deref(), Some(&[0u8, 0][..]));

        assert_eq!(state.data_size(), 5);
        assert!(!state.needs_flush());
        assert_eq!(fs::read(dir.join(DATA_PATH)).unwrap(), b"hello");
        let _ = fs::remove_dir_all(&dir);
    }
}
