// Request bookkeeping: hands out request IDs and remembers where each request is
// until the client has its result. Shared by all threads.
// The lock is only ever taken inside this file, and never held while a function runs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::stubs::Param;

// Where a request is, keyed by its request ID.
// TCP uses InProgress, Done and Failed: the result waits in the table for a heartbeat to collect it.
// UDP uses Queued, Assigned, InProgress and Sending: the worker sends the result itself, so the
// table only says where the request is (udp_design.md section 8). Done and Failed are still what
// run_call() returns. tcp2 doesn't use the table: nothing asks where a request is (tcp2_design.md).
pub(super) enum Progress {
    // Waiting in the queue for a free worker.
    #[cfg(feature = "udp")]
    Queued,
    // A worker has it and is waiting for the call on this port.
    #[cfg(feature = "udp")]
    Assigned(u16),
    // The call has arrived and is running.
    #[cfg(not(feature = "tcp2"))]
    InProgress,
    // The function has returned and the worker is sending the result.
    #[cfg(feature = "udp")]
    Sending,
    Done(Box<[Param]>),
    Failed,
}

#[cfg_attr(feature = "tcp2", allow(dead_code))] // tcp2 doesn't use the table
pub(super) struct RequestTable {
    // The first ID this server start handed out. Random, so after a restart, heartbeats for
    // the old server's IDs are rejected instead of picking up some new request's result.
    first: i32,
    // The next ID to hand out. Atomic so IDs stay unique when several threads ask at once.
    count: AtomicI32,
    // request ID -> progress. An entry exists from start() until remove() (TCP),
    // or from open() until close() (UDP).
    progress: Mutex<HashMap<i32, Progress>>,
    // (client token, client's counter) -> request ID, so a repeated REQUEST_ID gets the same ID.
    // Kept as long as the request's entry. Taken only on its own, never while holding progress.
    #[cfg(feature = "udp")]
    repeats: Mutex<HashMap<(u32, u32), i32>>,
}

impl RequestTable {
    pub(super) fn new() -> RequestTable {
        // Below 2^30, so the IDs have about a billion to go before they could reach i32::MAX.
        let first = rand::random_range(0..1 << 30);
        RequestTable {
            first,
            count: AtomicI32::new(first),
            progress: Mutex::new(HashMap::new()),
            #[cfg(feature = "udp")]
            repeats: Mutex::new(HashMap::new()),
        }
    }

    // Returns the next request ID: first, first + 1, first + 2, ...
    pub(super) fn new_id(&self) -> i32 {
        self.count.fetch_add(1, Ordering::Relaxed)
    }

    // True if id is one new_id() has handed out.
    #[cfg_attr(feature = "tcp2", allow(dead_code))] // tcp2 doesn't use the table
    pub(super) fn is_issued(&self, id: i32) -> bool {
        id >= self.first && id < self.count.load(Ordering::Relaxed)
    }

    // Marks id as in progress. Returns false if id was already started, so it isn't run twice.
    #[cfg(not(any(feature = "udp", feature = "tcp2")))]
    pub(super) fn start(&self, id: i32) -> bool {
        let mut progress = self.progress.lock().unwrap();
        if progress.contains_key(&id) {
            return false;
        }
        progress.insert(id, Progress::InProgress);
        true
    }

    // Records how a started request ended: Done(results) or Failed.
    #[cfg(not(any(feature = "udp", feature = "tcp2")))]
    pub(super) fn finish(&self, id: i32, finished: Progress) {
        self.progress.lock().unwrap().insert(id, finished);
    }

    // Lets f look at id's progress (None if unknown or already removed) while the table is locked,
    // and returns what f returns. Keep f short: other threads wait for the lock meanwhile.
    #[cfg_attr(feature = "tcp2", allow(dead_code))] // tcp2 doesn't use the table
    pub(super) fn with_progress<R>(&self, id: i32, f: impl FnOnce(Option<&Progress>) -> R) -> R {
        f(self.progress.lock().unwrap().get(&id))
    }

    // Deletes id's entry, once the client has acknowledged its result.
    #[cfg(not(any(feature = "udp", feature = "tcp2")))]
    pub(super) fn remove(&self, id: i32) {
        self.progress.lock().unwrap().remove(&id);
    }

    // ---- UDP ----

    // A REQUEST_ID from client with its counter: returns the request's ID, and true if it is new
    // (queued now) or false if this REQUEST_ID is a repeat and already has one.
    // Only the main thread calls this, so the check and the insert can't race.
    #[cfg(feature = "udp")]
    pub(super) fn open(&self, client: u32, counter: u32) -> (i32, bool) {
        if let Some(&id) = self.repeats.lock().unwrap().get(&(client, counter)) {
            return (id, false);
        }
        let id = self.new_id();
        self.progress.lock().unwrap().insert(id, Progress::Queued);
        self.repeats.lock().unwrap().insert((client, counter), id);
        (id, true)
    }

    // Moves id to a new state (Assigned, InProgress, Sending).
    #[cfg(feature = "udp")]
    pub(super) fn set(&self, id: i32, progress: Progress) {
        self.progress.lock().unwrap().insert(id, progress);
    }

    // Deletes id's entry and its repeat record: the result was delivered, or the worker gave up.
    #[cfg(feature = "udp")]
    pub(super) fn close(&self, id: i32, client: u32, counter: u32) {
        self.progress.lock().unwrap().remove(&id);
        self.repeats.lock().unwrap().remove(&(client, counter));
    }
}
