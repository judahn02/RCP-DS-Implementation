// The in-memory SharedState, the first version (--features memory): data.txt is loaded into
// memory at startup, and each flush rewrites the whole file from that copy. See shared_state.rs.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::path::{Path, PathBuf};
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
    // The contents of metadata.txt and data.txt, loaded once by new() and shared by every thread.
    // Each has its own RwLock: take .read() to look, .write() to change.
    // Changes stay in memory until flush_to_disk() writes them back to the file.
    metadata: Arc<RwLock<Vec<u8>>>,
    data: Arc<RwLock<Vec<u8>>>,
    // True when data has changed since it was loaded or last flushed, so a flush with
    // nothing new can skip the disk. Atomic, so threads can set it without another lock.
    dirty: Arc<AtomicBool>,
    // Where flush_to_disk() writes the data: data.txt in the folder given to open().
    data_path: Arc<PathBuf>,
    // TODO: add any per-thread fields.
}

// TODO: remove this allow once the file stubs use the lock table.
#[allow(dead_code)]
impl SharedState {
    // Loads metadata.txt and data.txt from the current directory (see open()).
    pub fn new() -> io::Result<SharedState> {
        SharedState::open(Path::new("."))
    }

    // Loads metadata.txt and data.txt from dir, creating either one (empty) if it doesn't exist.
    // Fails if a file exists but can't be read, or is missing and can't be created.
    pub fn open(dir: &Path) -> io::Result<SharedState> {
        let data_path = dir.join(DATA_PATH);
        Ok(SharedState {
            file_locks: Arc::new(Mutex::new(HashMap::new())),
            metadata: Arc::new(RwLock::new(load_or_create(&dir.join(METADATA_PATH))?)),
            data: Arc::new(RwLock::new(load_or_create(&data_path)?)),
            dirty: Arc::new(AtomicBool::new(false)),
            data_path: Arc::new(data_path),
        })
    }

    // ---- The in-memory copy of data.txt ----
    // These only touch memory. Nothing reaches the disk until flush_to_disk().

    // Copies out length bytes starting at offset. Bytes past the end of the data come back as
    // zeros, like blocks of a disk that were never written. None if the range runs past
    // MAX_DATA_SIZE, the largest the data can be.
    pub fn read_data(&self, offset: usize, length: usize) -> Option<Box<[u8]>> {
        let end = offset.checked_add(length).filter(|&end| end <= MAX_DATA_SIZE)?;
        let mut out = vec![0u8; length];
        let data = self.data.read().unwrap(); // shared lock: other readers may read at the same time
        // The part that exists is copied; the rest stays zero.
        let stored_end = end.min(data.len());
        if offset < stored_end {
            out[..stored_end - offset].copy_from_slice(&data[offset..stored_end]);
        }
        Some(out.into())
    }

    // Puts bytes at offset, overwriting what's there and growing the data if it runs past the end.
    // Writing past the end fills the gap with zero bytes. Returns how many bytes were written.
    // None if the data would grow past MAX_DATA_SIZE.
    pub fn write_data(&self, offset: usize, bytes: &[u8]) -> Option<usize> {
        let end = offset.checked_add(bytes.len()).filter(|&end| end <= MAX_DATA_SIZE)?;
        // An empty write is checked like any other, but changes nothing: growing the data for it
        // would record a size the file doesn't have, and later reads of that range would fail.
        if bytes.is_empty() {
            return Some(0);
        }
        let mut data = self.data.write().unwrap(); // exclusive lock: everyone else waits
        if data.len() < end {
            data.resize(end, 0);
        }
        data[offset..end].copy_from_slice(bytes);
        self.dirty.store(true, Ordering::Relaxed);
        Some(bytes.len())
    }

    // How many bytes the in-memory data holds right now.
    pub fn data_size(&self) -> usize {
        self.data.read().unwrap().len()
    }

    // True if data has changes that flush_to_disk() hasn't saved yet.
    pub fn needs_flush(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    // Writes the in-memory data to data.txt, replacing the whole file, and waits until
    // the disk has it. Returns false if nothing had changed, so nothing was written.
    pub fn flush_to_disk(&self) -> io::Result<bool> {
        // A shared lock is enough to read the data, and it stops write_data() from changing it
        // mid-flush, since writers need the lock alone. So the file always gets one whole snapshot.
        let data = self.data.read().unwrap();
        // Clear the flag while holding the lock: no write can slip in between and be lost.
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(false);
        }
        let result = write_and_sync(&self.data_path, &data);
        if result.is_err() {
            // The file wasn't updated, so the data is still unsaved.
            self.dirty.store(true, Ordering::Relaxed);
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

// Replaces the file's contents with bytes. sync_all() waits until the operating system has
// put them on the disk, not just in its own memory, so they survive a power cut.
fn write_and_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?; // creates the file, or empties it if it exists
    file.write_all(bytes)?;
    file.sync_all()
}
