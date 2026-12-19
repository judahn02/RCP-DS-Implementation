// The file-backed SharedState (the default build): data.txt is opened once and every read and
// write goes straight to it, so the server keeps no copy of the data. See shared_state.rs.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use super::{DATA_PATH, MAX_DATA_SIZE, METADATA_PATH};

// TODO: remove this allow once something uses the lock table and metadata.
#[allow(dead_code)]
#[derive(Clone)]
pub struct SharedState {
    // Shared by every thread: file name -> that file's lock.
    // RwLock allows many readers at once, or one writer alone.
    // The outer Mutex is only held while looking up or adding an entry.
    file_locks: Arc<Mutex<HashMap<String, Arc<RwLock<()>>>>>,
    // The contents of metadata.txt, loaded once by open() and shared by every thread.
    metadata: Arc<RwLock<Vec<u8>>>,
    // data.txt, opened once and kept open. Reads and writes go straight to the file at an offset
    // (read_at / write_at), so the server holds no copy of the data in its own memory.
    // A write lands in the operating system's page cache, which is fast; flush_to_disk() then
    // asks the OS to put the changed pages on the disk.
    data: Arc<File>,
    // Guards data, like a lock on the Vec did before: many reads at once, or one write alone,
    // so a read never sees half of a write. flush_to_disk() doesn't take it (see there).
    data_lock: Arc<RwLock<()>>,
    // data.txt's length in bytes. Only changed by write_data(), under data_lock.
    size: Arc<AtomicUsize>,
    // True when data has changed since it was opened or last flushed, so a flush with
    // nothing new can skip the disk. Atomic, so threads can set it without another lock.
    dirty: Arc<AtomicBool>,
    // TODO: add any per-thread fields.
}

// TODO: remove this allow once the file stubs use the lock table.
#[allow(dead_code)]
impl SharedState {
    // Opens metadata.txt and data.txt in the current directory (see open()).
    pub fn new() -> io::Result<SharedState> {
        SharedState::open(Path::new("."))
    }

    // Opens metadata.txt and data.txt in dir, creating either one (empty) if it doesn't exist.
    // An existing data.txt is kept as it is, never emptied.
    // Fails if a file exists but can't be opened or read, or is missing and can't be created.
    pub fn open(dir: &Path) -> io::Result<SharedState> {
        let data_path = dir.join(DATA_PATH);
        let existed = data_path.exists();
        // read + write, and create it if missing. No truncate: the old contents stay.
        let data = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&data_path)?;
        if !existed {
            println!("created empty {}", data_path.display());
        }
        let size = data.metadata()?.len() as usize;
        Ok(SharedState {
            file_locks: Arc::new(Mutex::new(HashMap::new())),
            metadata: Arc::new(RwLock::new(load_or_create(&dir.join(METADATA_PATH))?)),
            data: Arc::new(data),
            data_lock: Arc::new(RwLock::new(())),
            size: Arc::new(AtomicUsize::new(size)),
            dirty: Arc::new(AtomicBool::new(false)),
        })
    }

    // ---- data.txt ----

    // Copies out length bytes starting at offset. Bytes past the end of the data come back as
    // zeros, like blocks of a disk that were never written. None if the range runs past
    // MAX_DATA_SIZE, the largest the data can be, or if the file can't be read.
    pub fn read_data(&self, offset: usize, length: usize) -> Option<Box<[u8]>> {
        let end = offset.checked_add(length).filter(|&end| end <= MAX_DATA_SIZE)?;
        let mut out = vec![0u8; length];
        let _guard = self.data_lock.read().unwrap(); // shared: other readers may read at the same time
        // The part that exists is read from the file; the rest stays zero.
        let stored_end = end.min(self.size.load(Ordering::Acquire));
        if offset < stored_end {
            if let Err(e) = self.data.read_exact_at(&mut out[..stored_end - offset], offset as u64) {
                eprintln!("warning: read of {DATA_PATH} failed: {e}");
                return None;
            }
        }
        Some(out.into())
    }

    // Puts bytes at offset, overwriting what's there and growing the file if it runs past the end.
    // Writing past the end leaves a gap that reads back as zeros. Returns how many bytes were
    // written. None if the data would grow past MAX_DATA_SIZE, or if the file can't be written.
    // The bytes reach the OS's page cache, not necessarily the disk: see flush_to_disk().
    pub fn write_data(&self, offset: usize, bytes: &[u8]) -> Option<usize> {
        let end = offset.checked_add(bytes.len()).filter(|&end| end <= MAX_DATA_SIZE)?;
        // An empty write is checked like any other, but changes nothing: growing the data for it
        // would record a size the file doesn't have, and later reads of that range would fail.
        if bytes.is_empty() {
            return Some(0);
        }
        let _guard = self.data_lock.write().unwrap(); // exclusive: everyone else waits
        if let Err(e) = self.data.write_all_at(bytes, offset as u64) {
            eprintln!("warning: write to {DATA_PATH} failed: {e}");
            return None;
        }
        self.size.fetch_max(end, Ordering::Release);
        // Set after the write is in the file, so a flush that sees the flag covers this write.
        self.dirty.store(true, Ordering::Release);
        Some(bytes.len())
    }

    // How many bytes data.txt holds right now.
    pub fn data_size(&self) -> usize {
        self.size.load(Ordering::Acquire)
    }

    // True if data has changes that flush_to_disk() hasn't saved yet.
    pub fn needs_flush(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    // Waits until every write that finished before this call is on the disk, not just in the
    // OS's page cache, so it survives a crash or power cut. The OS writes only the pages that
    // changed. Returns false if nothing had changed since the last flush, so nothing was synced.
    pub fn flush_to_disk(&self) -> io::Result<bool> {
        // No data_lock here: syncing can take a long time on an HDD, and writes shouldn't stall
        // behind it. Each write is in the file before it sets dirty, so clearing the flag first
        // and then syncing covers every write that set it. A write that lands during the sync
        // sets the flag again and is saved by the next flush.
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        // sync_data() is fdatasync: the file's contents and its length, not times like "modified".
        let result = self.data.sync_data();
        if result.is_err() {
            // The disk may not have the data, so it is still unsaved.
            self.dirty.store(true, Ordering::Release);
        }
        result.map(|()| true)
    }

    // Returns the lock for a file, adding one the first time the file is seen.
    // Use it as: let lock = state.file_lock(name); let _guard = lock.read().unwrap();
    // (or .write() before changing the file). The file stays locked until _guard goes away.
    pub fn file_lock(&self, name: &str) -> Arc<RwLock<()>> {
        let mut table = self.file_locks.lock().unwrap();
        table.entry(name.to_string()).or_default().clone()
    }
}

// Returns the file's bytes. A missing file is created empty, and its contents are then empty too.
fn load_or_create(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::write(path, [])?;
            println!("created empty {}", path.display());
            Ok(Vec::new())
        }
        Err(e) => Err(e),
    }
}
