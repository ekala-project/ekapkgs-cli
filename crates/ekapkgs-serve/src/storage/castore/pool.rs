//! Lazily opened read-only connection pool and the directory blob cache.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ekapkgs_protocol::ekapkgs::v1::CaDirectory;
use rusqlite::Connection;

use super::CastoreBackend;
use super::db::open_db_reader;

/// Simple bounded LRU cache for CAS directory blobs.
///
/// Keyed by blake3 digest. Capped by entry count (not bytes) since
/// directories are small (typically < 4 KiB). Uses a `HashMap` for O(1)
/// lookup and a `VecDeque` for LRU eviction order.
pub(super) struct DirCache {
    pub(super) map: std::collections::HashMap<[u8; 32], CaDirectory>,
    order: std::collections::VecDeque<[u8; 32]>,
    pub(super) capacity: usize,
}

/// Maximum number of directory entries in the LRU cache.
pub(super) const DIR_CACHE_CAPACITY: usize = 4096;

impl DirCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            map: std::collections::HashMap::with_capacity(capacity),
            order: std::collections::VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub(super) fn get(&mut self, digest: &[u8; 32]) -> Option<CaDirectory> {
        if self.map.contains_key(digest) {
            // Move to back (most recently used).
            self.order.retain(|d| d != digest);
            self.order.push_back(*digest);
            self.map.get(digest).cloned()
        } else {
            None
        }
    }

    pub(super) fn insert(&mut self, digest: [u8; 32], dir: CaDirectory) {
        if self.map.contains_key(&digest) {
            // Already present — update and move to back.
            self.order.retain(|d| d != &digest);
        } else if self.map.len() >= self.capacity {
            // Evict the least recently used entry.
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(digest);
        self.map.insert(digest, dir);
    }
}

/// A lazily-initialized read-only SQLite connection slot.
///
/// The connection is opened on first lock, avoiding the cost of opening all
/// pool connections at startup. Once open, the connection is reused.
pub(super) struct LazyReader {
    pub(super) inner: Mutex<Option<Connection>>,
    /// Interrupt handle for the open connection, kept outside `inner` so a
    /// long-running query can be cancelled without taking the slot's lock.
    interrupt: Mutex<Option<rusqlite::InterruptHandle>>,
    db_path: PathBuf,
    /// When the slot was last locked, in seconds since `epoch`.
    last_used: AtomicU64,
    epoch: Instant,
}

impl LazyReader {
    pub(super) fn new(db_path: PathBuf, epoch: Instant) -> Self {
        Self {
            inner: Mutex::new(None),
            interrupt: Mutex::new(None),
            db_path,
            last_used: AtomicU64::new(0),
            epoch,
        }
    }

    fn touch(&self) {
        self.last_used
            .store(self.epoch.elapsed().as_secs(), Ordering::Relaxed);
    }

    /// Seconds since the slot was last locked.
    fn idle_secs(&self) -> u64 {
        self.epoch
            .elapsed()
            .as_secs()
            .saturating_sub(self.last_used.load(Ordering::Relaxed))
    }

    /// Open the connection into an empty slot.
    fn open_into(&self, slot: &mut Option<Connection>) {
        match open_db_reader(&self.db_path) {
            Ok(conn) => {
                *self.interrupt.lock().expect("reader interrupt lock") =
                    Some(conn.get_interrupt_handle());
                *slot = Some(conn);
            },
            Err(e) => {
                tracing::error!("failed to open reader connection: {e}");
            },
        }
    }

    /// Lock this slot, opening the connection on first use.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Connection>> {
        let mut guard = self.inner.lock().expect("lazy reader lock");
        self.touch();
        if guard.is_none() {
            self.open_into(&mut guard);
        }
        guard
    }

    /// Try to lock without blocking.
    fn try_lock(&self) -> Option<std::sync::MutexGuard<'_, Option<Connection>>> {
        let mut guard = self.inner.try_lock().ok()?;
        self.touch();
        if guard.is_none() {
            self.open_into(&mut guard);
        }
        Some(guard)
    }

    /// Cancel whatever query this connection is running, so its read
    /// snapshot is released.
    pub(super) fn interrupt(&self) {
        if let Some(handle) = self
            .interrupt
            .lock()
            .expect("reader interrupt lock")
            .as_ref()
        {
            handle.interrupt();
        }
    }

    /// Close the connection if the slot is idle. Returns `false` if it is
    /// still in use.
    pub(super) fn close_if_idle(&self) -> bool {
        let Ok(mut guard) = self.inner.try_lock() else {
            return false;
        };
        *self.interrupt.lock().expect("reader interrupt lock") = None;
        *guard = None;
        true
    }

    /// Close the connection if it is open and hasn't been used for
    /// `max_idle_secs`, freeing its page cache and its mmap of the database.
    /// Returns `true` if it was closed.
    pub(super) fn close_if_unused_for(&self, max_idle_secs: u64) -> bool {
        if self.idle_secs() < max_idle_secs {
            return false;
        }
        let Ok(mut guard) = self.inner.try_lock() else {
            return false;
        };
        if guard.is_none() {
            return false;
        }
        *self.interrupt.lock().expect("reader interrupt lock") = None;
        *guard = None;
        true
    }
}

/// Guard wrapping a lazily-opened reader connection. Implements
/// `Deref<Target = Connection>` so callsites are unchanged.
pub(super) struct ReaderGuard<'a>(std::sync::MutexGuard<'a, Option<Connection>>);

impl std::ops::Deref for ReaderGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0.as_ref().expect("reader connection not initialized")
    }
}

impl CastoreBackend {
    /// Acquire a read-only connection from the pool.
    ///
    /// Takes the first free connection in pool order, so light load keeps
    /// reusing the same few connections and the rest stay closed (each open
    /// one holds a page cache and its own mmap of the database). Falls back
    /// to blocking on the first slot if all are busy. Connections are opened
    /// lazily on first use.
    pub(super) fn acquire_reader(&self) -> ReaderGuard<'_> {
        for reader in &self.read_pool {
            if let Some(guard) = reader.try_lock() {
                return ReaderGuard(guard);
            }
        }
        // All readers busy — block on the first one.
        ReaderGuard(self.read_pool[0].lock())
    }
}
