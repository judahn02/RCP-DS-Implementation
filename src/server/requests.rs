// Request bookkeeping: hands out request IDs and remembers where each request is
// until the client collects its result. Shared by all worker threads.
// The lock is only ever taken inside this file, and never held while a function runs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::stubs::Param;

// Where a request is, keyed by its request ID.
pub(super) enum Progress {
    InProgress,
    Done(Box<[Param]>),
    Failed,
}

pub(super) struct RequestTable {
    // The first ID this server start handed out. Random, so after a restart, heartbeats for
    // the old server's IDs are rejected instead of picking up some new request's result.
    first: i32,
    // The next ID to hand out. Atomic so IDs stay unique when several threads ask at once.
    count: AtomicI32,
    // request ID -> progress. An entry exists from start() until remove().
    progress: Mutex<HashMap<i32, Progress>>,
}

impl RequestTable {
    pub(super) fn new() -> RequestTable {
        // Below 2^30, so the IDs have about a billion to go before they could reach i32::MAX.
        let first = rand::random_range(0..1 << 30);
        RequestTable {
            first,
            count: AtomicI32::new(first),
            progress: Mutex::new(HashMap::new()),
        }
    }

    // Returns the next request ID: first, first + 1, first + 2, ...
    pub(super) fn new_id(&self) -> i32 {
        self.count.fetch_add(1, Ordering::Relaxed)
    }

    // True if id is one new_id() has handed out.
    pub(super) fn is_issued(&self, id: i32) -> bool {
        id >= self.first && id < self.count.load(Ordering::Relaxed)
    }

    // Marks id as in progress. Returns false if id was already started, so it isn't run twice.
    pub(super) fn start(&self, id: i32) -> bool {
        let mut progress = self.progress.lock().unwrap();
        if progress.contains_key(&id) {
            return false;
        }
        progress.insert(id, Progress::InProgress);
        true
    }

    // Records how a started request ended: Done(results) or Failed.
    pub(super) fn finish(&self, id: i32, finished: Progress) {
        self.progress.lock().unwrap().insert(id, finished);
    }

    // Lets f look at id's progress (None if unknown or already removed) while the table is locked,
    // and returns what f returns. Keep f short: other threads wait for the lock meanwhile.
    pub(super) fn with_progress<R>(&self, id: i32, f: impl FnOnce(Option<&Progress>) -> R) -> R {
        f(self.progress.lock().unwrap().get(&id))
    }

    // Deletes id's entry, once the client has acknowledged its result.
    pub(super) fn remove(&self, id: i32) {
        self.progress.lock().unwrap().remove(&id);
    }
}
