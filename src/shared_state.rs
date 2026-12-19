// State the server's functions can use between calls.
//
// The server clones one SharedState per worker thread, and each handler gets &mut to its
// thread's clone. What a clone shares is decided by each field's type:
//   - a plain field (i32, Vec, String, ...) is copied, so each thread has its own;
//   - a field behind an Arc is shared: every clone points at the same data.
// Anything all threads must agree on, like the file lock table, goes behind an Arc.
//
// Two versions of how data.txt is stored, picked at build time like the wire format (stubs.rs):
//   file (default): data.txt is opened once, and every read and write goes straight to the file.
//                   A flush syncs only the pages that changed (src/shared_state/file.rs).
//   memory (--features memory): the first version. data.txt is loaded into memory at startup,
//                   and a flush rewrites the whole file from that copy (src/shared_state/memory.rs).
// Both have the same functions and behave the same, apart from speed and memory use. Only the
// server uses SharedState, so the bridges don't need to be built the same way.
// Both are compiled for the tests, which run against each.

#[cfg(any(not(feature = "memory"), test))]
mod file;
#[cfg(any(feature = "memory", test))]
mod memory;
#[cfg(not(feature = "memory"))]
pub use file::SharedState;
#[cfg(feature = "memory")]
pub use memory::SharedState;

// Which version this build uses, for the trace file header: 1 = memory, 2 = file.
pub const STORAGE: u8 = if cfg!(feature = "memory") { 1 } else { 2 };

// The server's files. Relative paths, so they are found in (or created in)
// the directory the server is started from.
pub const METADATA_PATH: &str = "metadata.txt";
pub const DATA_PATH: &str = "data.txt";

// The data may not grow past this, so one bad write offset can't make the server use gigabytes.
// It is also the NBD disk's size (nbd_bridge.rs). 256 MiB: big enough that fio's random I/Os
// rarely collide, and well below i32::MAX, since offsets travel as i32.
// It can be bigger than one message (stubs.rs MAX_MESSAGE): no single read or write moves it all.
pub const MAX_DATA_SIZE: usize = 256 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::{DATA_PATH, MAX_DATA_SIZE, METADATA_PATH};
    use std::fs;

    // A fresh, empty folder for one test's files, removed again when the test ends.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("rcp_shared_state_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // The same tests for each version: storage_tests!(name, path::to::SharedState) makes a module
    // `name` of them. Folder names include the version, since the tests run in parallel.
    macro_rules! storage_tests {
        ($version:ident, $State:ty) => {
            mod $version {
                use super::*;
                type State = $State;

                fn temp(test: &str) -> TempDir {
                    TempDir::new(&format!("{}_{test}", stringify!($version)))
                }

                #[test]
                fn creates_missing_files() {
                    let dir = temp("create");
                    let state = State::open(&dir.0).unwrap();
                    assert!(dir.0.join(DATA_PATH).exists());
                    assert!(dir.0.join(METADATA_PATH).exists());
                    assert_eq!(state.data_size(), 0);
                    assert!(!state.needs_flush());
                }

                #[test]
                fn write_then_read_back() {
                    let dir = temp("rw");
                    let state = State::open(&dir.0).unwrap();
                    assert_eq!(state.write_data(4096, &[7u8; 100]), Some(100));
                    assert_eq!(state.data_size(), 4196);
                    assert!(state.needs_flush());
                    // The gap before the write, and the part past the end, read back as zeros.
                    let out = state.read_data(4000, 300).unwrap();
                    assert!(out[..96].iter().all(|&b| b == 0));
                    assert!(out[96..196].iter().all(|&b| b == 7));
                    assert!(out[196..].iter().all(|&b| b == 0));
                    // Entirely past the end: all zeros.
                    assert!(state.read_data(1 << 20, 10).unwrap().iter().all(|&b| b == 0));
                }

                #[test]
                fn rejects_ranges_past_the_limit() {
                    let dir = temp("limit");
                    let state = State::open(&dir.0).unwrap();
                    assert_eq!(state.read_data(MAX_DATA_SIZE - 1, 2), None);
                    assert_eq!(state.write_data(MAX_DATA_SIZE - 1, &[1, 2]), None);
                    assert_eq!(state.write_data(usize::MAX, &[1]), None);
                    assert_eq!(state.data_size(), 0);
                }

                #[test]
                fn flush_clears_dirty_and_keeps_the_data() {
                    let dir = temp("flush");
                    {
                        let state = State::open(&dir.0).unwrap();
                        assert!(!state.flush_to_disk().unwrap()); // nothing written yet
                        state.write_data(0, b"hello").unwrap();
                        assert!(state.flush_to_disk().unwrap());
                        assert!(!state.needs_flush());
                        assert!(!state.flush_to_disk().unwrap());
                    }
                    // Opening again finds the flushed data.
                    let state = State::open(&dir.0).unwrap();
                    assert_eq!(state.data_size(), 5);
                    assert_eq!(&*state.read_data(0, 5).unwrap(), b"hello");
                    assert_eq!(fs::read(dir.0.join(DATA_PATH)).unwrap(), b"hello");
                }
            }
        };
    }

    storage_tests!(file, super::super::file::SharedState);
    storage_tests!(memory, super::super::memory::SharedState);
}
