//! Content-addressed storage backend.
//!
//! Decomposes NARs into a Merkle tree of blake3-hashed chunks using FastCDC
//! for content-defined chunking. Identical file contents across store paths
//! are stored only once.
//!
//! On-disk layout:
//!   {root}/chunks/{hex[0..4]}/{hex}.chunk  — chunks of at least `INLINE_THRESHOLD` bytes
//!   {root}/packs/pack-NNNNNN.dat           — smaller chunks (see `super::pack`)
//!   {root}/castore.db                      — SQLite metadata

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ekapkgs_nix::bloom::BloomFilter;
use ekapkgs_nix::nar::{
    ChunkReader, NarDirectoryEntry, NarNode, NarVisitor, parse_nar_stream, write_nar_streaming,
};
use ekapkgs_protocol::ekapkgs::v1::{
    B3Digest, CaDirectory, CaDirectoryEntry, CaDirectoryNode, CaFileNode, CaNode, CaSymlinkNode,
    ChunkMeta, MemoryComponent,
};
use prost::Message;
use rusqlite::{Connection, params};

use super::pack::{self, PackStore};
use super::{NarInfo, StorageBackend};

/// A file digest and its ordered list of (chunk_digest, chunk_size) pairs.
type FileChunkMap = Vec<([u8; 32], Vec<([u8; 32], u64)>)>;

/// Combined result of a single CAS tree walk: missing chunks, directory data,
/// and file-to-chunk mappings.
type CasTreeWalkResult = (Vec<ChunkMeta>, Vec<([u8; 32], CaDirectory)>, FileChunkMap);

/// FastCDC chunking parameters.
const CHUNK_MIN: u32 = 16 * 1024; // 16 KiB
const CHUNK_AVG: u32 = 64 * 1024; // 64 KiB
const CHUNK_MAX: u32 = 256 * 1024; // 256 KiB

/// Chunks smaller than this go into pack files instead of their own file.
const INLINE_THRESHOLD: usize = 1024;

/// Largest buffer `get_nar` reserves from the narinfo's `NarSize`, so bad
/// metadata can't make it allocate unbounded memory up front.
const GET_NAR_MAX_RESERVE: u64 = 1024 * 1024 * 1024;

/// Default zstd compression level for on-disk chunk storage.
///
/// `zstd_level = NULL` means the chunk is either in a pack (`pack_id IS NOT
/// NULL`) or an incompressible raw file — never attempt compression again.
const DEFAULT_CHUNK_LEVEL: i32 = 3;

/// How often long-running background tasks log their progress.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Current database schema. Version 2 moved small chunk data into pack files
/// and made the blob-keyed tables `WITHOUT ROWID`. Older databases are copied
/// into a fresh v2 database in the background (see `open_db`).
const SCHEMA_VERSION: i64 = 2;

/// Configuration for chunk compression.
#[derive(Debug, Clone)]
pub struct ChunkCompressionConfig {
    /// Zstd compression level for on-disk chunks. Default: 3.
    pub level: i32,
    /// Whether to compress chunks at all. When false, all chunks are stored
    /// raw regardless of `level`.
    pub enabled: bool,
}

impl Default for ChunkCompressionConfig {
    fn default() -> Self {
        Self {
            level: DEFAULT_CHUNK_LEVEL,
            enabled: true,
        }
    }
}

/// Represents the client's set of already-cached chunk digests.
///
/// Either an exact hash set (from the flat `have_chunks` list) or a
/// probabilistic bloom filter (compact, ~1% FPR).
pub enum ChunkHaveCheck {
    Exact(HashSet<[u8; 32]>),
    Bloom(BloomFilter),
}

impl ChunkHaveCheck {
    /// Returns `true` if the client (probably) already has this chunk.
    pub fn contains(&self, digest: &[u8; 32]) -> bool {
        match self {
            Self::Exact(set) => set.contains(digest),
            Self::Bloom(bf) => bf.maybe_contains(digest),
        }
    }
}

/// Simple bounded LRU cache for CAS directory blobs.
///
/// Keyed by blake3 digest. Capped by entry count (not bytes) since
/// directories are small (typically < 4 KiB). Uses a `HashMap` for O(1)
/// lookup and a `VecDeque` for LRU eviction order.
struct DirCache {
    map: std::collections::HashMap<[u8; 32], CaDirectory>,
    order: std::collections::VecDeque<[u8; 32]>,
    capacity: usize,
}

/// Maximum number of directory entries in the LRU cache.
const DIR_CACHE_CAPACITY: usize = 4096;

impl DirCache {
    fn new(capacity: usize) -> Self {
        Self {
            map: std::collections::HashMap::with_capacity(capacity),
            order: std::collections::VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn get(&mut self, digest: &[u8; 32]) -> Option<CaDirectory> {
        if self.map.contains_key(digest) {
            // Move to back (most recently used).
            self.order.retain(|d| d != digest);
            self.order.push_back(*digest);
            self.map.get(digest).cloned()
        } else {
            None
        }
    }

    fn insert(&mut self, digest: [u8; 32], dir: CaDirectory) {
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
struct LazyReader {
    inner: Mutex<Option<Connection>>,
    /// Interrupt handle for the open connection, kept outside `inner` so a
    /// long-running query can be cancelled without taking the slot's lock.
    interrupt: Mutex<Option<rusqlite::InterruptHandle>>,
    db_path: PathBuf,
    /// When the slot was last locked, in seconds since `epoch`.
    last_used: AtomicU64,
    epoch: Instant,
}

impl LazyReader {
    fn new(db_path: PathBuf, epoch: Instant) -> Self {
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
    fn interrupt(&self) {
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
    fn close_if_idle(&self) -> bool {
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
    fn close_if_unused_for(&self, max_idle_secs: u64) -> bool {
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
struct ReaderGuard<'a>(std::sync::MutexGuard<'a, Option<Connection>>);

impl std::ops::Deref for ReaderGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0.as_ref().expect("reader connection not initialized")
    }
}

/// How long cached storage stats remain valid before recomputation.
const CACHE_STATS_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Snapshot of aggregate storage statistics, computed once and cached.
#[derive(Clone, Default)]
pub struct CacheStats {
    pub paths: u64,
    pub nar_size: u64,
    pub chunks: u64,
    pub chunk_bytes: u64,
    pub unique_files: u64,
    pub file_chunk_refs: u64,
    pub disk_bytes: u64,
    pub inline_chunks: u64,
    pub compressed_chunks: u64,
    /// Total size of the pack files on disk.
    pub pack_bytes: u64,
    /// Pack bytes no chunk row points at (left by GC or failed uploads).
    pub pack_dead_bytes: u64,
}

pub struct CastoreBackend {
    root: PathBuf,
    /// Write connection — used for mutations (put_nar, eviction, access updates).
    db: Mutex<Connection>,
    /// Pool of read-only connections for concurrent query serving.
    /// SQLite WAL mode supports unlimited concurrent readers.
    /// Connections are opened lazily on first use and closed again by
    /// `spawn_wal_maintenance` once they sit unused, so each open connection
    /// (page cache plus its own mmap of the database) costs memory only
    /// while the load needs it.
    read_pool: Vec<LazyReader>,
    /// LRU cache for directory blobs to avoid repeated SQLite reads
    /// during CAS tree walks.
    dir_cache: Mutex<DirCache>,
    /// Server-side bloom filter of all chunk digests for fast non-existence
    /// checks. ~9 MiB for 5M chunks at 0.1% FPR. Negative lookups avoid
    /// SQLite entirely; positive lookups are confirmed with a real query.
    chunk_bloom: Mutex<BloomFilter>,
    /// Bloom filter of store path hashes for fast has_narinfo rejection.
    /// Definite negatives skip SQLite entirely; positives are confirmed
    /// with a real query to avoid false-positive narinfo lookups.
    path_bloom: Mutex<BloomFilter>,
    /// Cached aggregate stats with TTL to avoid repeated full-table scans.
    stats_cache: Mutex<(Instant, CacheStats)>,
    /// Chunk compression configuration.
    chunk_compression: ChunkCompressionConfig,
    /// Whether to compress reconstructed NARs (Compression: zstd in narinfo).
    compress_nars: bool,
    /// Set to `true` once the background bloom filter warmup completes.
    /// While `false`, bloom lookups are bypassed (return `true` = "maybe
    /// present") so the server can accept requests immediately at startup.
    bloom_ready: AtomicBool,
    /// Set to `true` once `path_files` is complete and the GC indexes exist,
    /// i.e. after the background backfill or corruption recovery finishes.
    /// While `false`, GC eviction is skipped.
    path_files_ready: AtomicBool,
    /// Pack files holding chunks smaller than `INLINE_THRESHOLD`.
    packs: PackStore,
    /// A database (corrupt, or an older schema) whose rows still need copying
    /// into the live one. When `Some`, background recovery copies them.
    recover_from: Option<PathBuf>,
    /// Path to the database file, used by the background integrity check.
    db_path: PathBuf,
    /// `true` once the database is known to be intact: either the previous
    /// instance shut down cleanly, the DB was freshly created, or the
    /// background integrity check passed. The clean-shutdown sentinel is only
    /// written when this is set, so an unfinished check re-runs next startup.
    integrity_verified: AtomicBool,
    /// Set by `shutdown`. Background loops check it and stop early so their
    /// read snapshots don't keep the final WAL checkpoint from completing.
    shutting_down: AtomicBool,
    /// Interrupt handle for the background integrity check's connection while
    /// it runs, so shutdown can cancel the scan.
    integrity_interrupt: Mutex<Option<rusqlite::InterruptHandle>>,
}

impl CastoreBackend {
    /// Create a new CAS backend rooted at the given directory.
    pub fn new(
        root: PathBuf,
        chunk_config: ChunkCompressionConfig,
        compress_nars: bool,
    ) -> color_eyre::Result<Self> {
        let started = Instant::now();
        tracing::info!("Creating CAS store at directory {}", root.display());
        std::fs::create_dir_all(root.join("chunks"))?;

        let db_path = root.join("castore.db");
        let OpenDbResult {
            conn,
            recover_from,
            needs_backfill,
            needs_integrity_check,
        } = open_db(&db_path)?;

        let t = Instant::now();
        let packs = PackStore::open(root.join("packs"))?;
        tracing::info!(
            "Opened pack store ({} existing packs) in {:?}",
            packs.pack_count(),
            t.elapsed()
        );

        // Migrate: move any existing on-disk directories into SQLite.
        let dirs_path = root.join("dirs");
        if dirs_path.is_dir() {
            let t = Instant::now();
            migrate_dirs_to_db(&conn, &dirs_path)?;
            tracing::info!("Directory migration finished in {:?}", t.elapsed());
        }

        // Create a pool of lazy read-only connection slots.
        // Connections are opened on first use to avoid startup overhead.
        let num_readers = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(4)
            .clamp(4, 16);
        let mut read_pool = Vec::with_capacity(num_readers);
        let epoch = Instant::now();
        for _ in 0..num_readers {
            read_pool.push(LazyReader::new(db_path.clone(), epoch));
        }

        tracing::info!(
            "Chunk compression: enabled={}, level={}; NAR compression: {}",
            chunk_config.enabled,
            chunk_config.level,
            compress_nars,
        );

        let pending = |yes: bool| if yes { "pending" } else { "not needed" };
        tracing::info!(
            "CAS store opened in {:?} ({num_readers} reader connections, opened on first use); \
             background tasks: integrity check {}, recovery {}, path_files backfill {}",
            started.elapsed(),
            pending(needs_integrity_check),
            recover_from.as_ref().map_or_else(
                || "not needed".to_owned(),
                |p| format!("from {}", p.display())
            ),
            pending(needs_backfill && recover_from.is_none()),
        );

        let backend = Self {
            root,
            db: Mutex::new(conn),
            read_pool,
            dir_cache: Mutex::new(DirCache::new(DIR_CACHE_CAPACITY)),
            chunk_bloom: Mutex::new(BloomFilter::new(1024)),
            path_bloom: Mutex::new(BloomFilter::new(1024)),
            // Seed with epoch so the first call to cache_stats() triggers a refresh.
            stats_cache: Mutex::new((Instant::now(), CacheStats::default())),
            chunk_compression: chunk_config,
            compress_nars,
            bloom_ready: AtomicBool::new(false),
            // Recovery fills path_files and drops the GC indexes while it
            // runs, so GC has to wait for it too.
            path_files_ready: AtomicBool::new(!needs_backfill && recover_from.is_none()),
            packs,
            recover_from,
            db_path,
            integrity_verified: AtomicBool::new(!needs_integrity_check),
            shutting_down: AtomicBool::new(false),
            integrity_interrupt: Mutex::new(None),
        };

        Ok(backend)
    }

    /// Returns `true` when the `path_files` table is fully populated and
    /// GC eviction can safely rely on it for reference checking.
    pub fn path_files_ready(&self) -> bool {
        self.path_files_ready.load(Ordering::Acquire)
    }

    /// Spawn a background thread to build bloom filters and compute initial
    /// stats.  Until this completes, bloom lookups are bypassed (every query
    /// falls through to SQLite) so the server can start accepting requests
    /// immediately.
    pub fn spawn_warmup(self: &Arc<Self>) {
        let backend = Arc::clone(self);
        std::thread::Builder::new()
            .name("cas-warmup".into())
            .spawn(move || {
                let t = Instant::now();
                tracing::info!("Background warmup started (bloom filters, storage stats)");

                // During recovery the blooms stay bypassed so recovered rows
                // are visible as soon as they land; recovery builds them when
                // it finishes.
                if backend.recover_from.is_none() {
                    backend.rebuild_blooms();
                } else {
                    tracing::info!("Bloom filters deferred until recovery finishes");
                }

                // Best-effort stats warmup; failures are harmless since
                // cache_stats() will recompute on demand.
                let stats_t = Instant::now();
                match backend.compute_stats() {
                    Ok(stats) => {
                        tracing::info!(
                            "Computed storage stats in {:?}: {} paths, {} chunks",
                            stats_t.elapsed(),
                            stats.paths,
                            stats.chunks
                        );
                        *backend.stats_cache.lock().expect("stats cache lock") =
                            (Instant::now(), stats);
                    },
                    Err(e) => tracing::warn!("Computing storage stats failed: {e:#}"),
                }

                tracing::info!("Background warmup completed in {:?}", t.elapsed());
            })
            .expect("failed to spawn warmup thread");
    }

    /// Returns `true` once the database is known to be intact.
    pub fn integrity_verified(&self) -> bool {
        self.integrity_verified.load(Ordering::Acquire)
    }

    /// Spawn a background thread that runs `PRAGMA quick_check` when the
    /// previous instance did not shut down cleanly.
    ///
    /// The check scans every page, which can take minutes on a large cache, so
    /// it must not block startup (systemd would kill the service before it
    /// becomes ready). The server keeps serving while the check runs.
    ///
    /// If corruption is found, a marker file is written next to the database
    /// and the process exits with a failure status. On the next start (via
    /// systemd `Restart=on-failure`), `open_db` sees the marker, moves the
    /// corrupt database aside and salvages what it can in the background.
    pub fn spawn_integrity_check(self: &Arc<Self>) {
        if self.integrity_verified() {
            return;
        }
        let backend = Arc::clone(self);
        std::thread::Builder::new()
            .name("cas-integrity".into())
            .spawn(move || {
                let t = Instant::now();
                tracing::info!(
                    "previous shutdown was unclean — running background integrity check"
                );
                match run_quick_check(&backend.db_path, Some(&backend.integrity_interrupt)) {
                    IntegrityResult::Ok => {
                        backend.integrity_verified.store(true, Ordering::Release);
                        tracing::info!("integrity check passed in {:?}", t.elapsed());
                    },
                    IntegrityResult::Corrupt(detail) => {
                        tracing::error!(
                            "database corruption detected in {}: {detail}",
                            backend.db_path.display()
                        );
                        let marker = recovery_marker_path(&backend.db_path);
                        if let Err(e) = std::fs::write(&marker, detail.as_bytes()) {
                            tracing::error!(
                                "failed to write recovery marker {}: {e}",
                                marker.display()
                            );
                        }
                        tracing::error!(
                            "exiting so the corrupt database is moved aside and recovered on \
                             restart"
                        );
                        std::process::exit(EXIT_DB_CORRUPT);
                    },
                    IntegrityResult::Error(e) => {
                        // Not proof of corruption (e.g. I/O hiccup). Leave the
                        // sentinel dirty so the check runs again next start.
                        tracing::warn!("integrity check could not complete: {e:#}");
                    },
                }
            })
            .expect("failed to spawn integrity check thread");
    }

    /// Spawn a background thread that copies rows from `recover_from` (a
    /// corrupt database, or one with an older schema) into the live database.
    /// The server is already running; this fills it back in so clients don't
    /// have to re-push everything.
    ///
    /// Bloom filters stay bypassed (every lookup goes to SQLite) until
    /// recovery finishes, so recovered rows are served as soon as they land.
    pub fn spawn_recovery(self: &Arc<Self>) {
        let Some(source) = self.recover_from.clone() else {
            return;
        };
        let backend = Arc::clone(self);
        std::thread::Builder::new()
            .name("cas-recovery".into())
            .spawn(move || backend.run_recovery(&source))
            .expect("failed to spawn recovery thread");
    }

    fn run_recovery(&self, source: &Path) {
        tracing::info!("starting background recovery from {}", source.display());
        let t = Instant::now();
        match recover_from_corrupt(self, source) {
            Ok(stats) => {
                tracing::info!(
                    "recovery complete in {:?}: {} paths, {} chunks, {} file_chunks, {} \
                     directories copied ({} row errors skipped); {} can be deleted",
                    t.elapsed(),
                    stats.paths,
                    stats.chunks,
                    stats.file_chunks,
                    stats.directories,
                    stats.errors,
                    source.display(),
                );
                // Done: don't resume on the next start.
                let _ = std::fs::remove_file(recover_from_marker_path(&self.db_path));
            },
            Err(e) => {
                // The marker stays, so the next start tries again.
                tracing::warn!("background recovery failed: {e:#}");
            },
        }
        // Whatever was copied is now in the live DB (and the GC indexes are
        // back), so build the blooms and let GC run.
        self.rebuild_blooms();
        self.path_files_ready.store(true, Ordering::Release);
        self.invalidate_stats_cache();
    }

    /// Spawn a background thread to backfill the `path_files` table from
    /// existing `cas_paths` root nodes.  Until this completes, GC eviction
    /// is skipped since the reference table is incomplete.
    pub fn spawn_backfill(self: &Arc<Self>) {
        // Recovery populates path_files itself.
        if self.path_files_ready.load(Ordering::Acquire) || self.recover_from.is_some() {
            return;
        }
        let backend = Arc::clone(self);
        std::thread::Builder::new()
            .name("cas-backfill".into())
            .spawn(move || {
                let t = Instant::now();
                tracing::info!("starting background path_files backfill");

                const BATCH_SIZE: usize = 1_000;
                let mut offset: usize = 0;
                let mut total: usize = 0;
                let mut last_log = Instant::now();

                loop {
                    // Read a batch of paths from a reader connection.
                    let batch: Vec<(String, Vec<u8>)> = {
                        let db = backend.acquire_reader();
                        let mut stmt = db
                            .prepare("SELECT hash, root_node FROM cas_paths LIMIT ?1 OFFSET ?2")
                            .unwrap_or_else(|e| panic!("backfill prepare: {e}"));
                        let rows = stmt
                            .query_map(params![BATCH_SIZE as i64, offset as i64], |row| {
                                Ok((row.get(0)?, row.get(1)?))
                            })
                            .unwrap_or_else(|e| panic!("backfill query: {e}"));
                        rows.filter_map(std::result::Result::ok).collect()
                    };

                    if batch.is_empty() {
                        break;
                    }

                    // Process and write through the write connection in a
                    // short transaction.
                    {
                        let db = backend.db.lock().expect("backfill write lock");
                        let tx = db.unchecked_transaction().expect("backfill tx");
                        for (hash, root_bytes) in &batch {
                            if let Ok(root_node) = CaNode::decode(root_bytes.as_slice()) {
                                let mut file_digests = HashSet::new();
                                CastoreBackend::collect_file_digests_from_tree(
                                    &tx,
                                    &root_node,
                                    &mut file_digests,
                                );
                                for fd in &file_digests {
                                    let _ = tx.execute(
                                        "INSERT OR IGNORE INTO path_files (path_hash, \
                                         file_digest) VALUES (?1, ?2)",
                                        params![hash, fd.as_slice()],
                                    );
                                }
                            }
                        }
                        tx.commit().expect("backfill commit");
                    }

                    total += batch.len();
                    offset += batch.len();
                    if last_log.elapsed() >= PROGRESS_INTERVAL {
                        tracing::info!(
                            "path_files backfill: {total} paths so far ({:?})",
                            t.elapsed()
                        );
                        last_log = Instant::now();
                    }

                    if batch.len() < BATCH_SIZE {
                        break;
                    }
                }

                backend.path_files_ready.store(true, Ordering::Release);
                tracing::info!(
                    "path_files backfill complete: {total} paths in {:?}",
                    t.elapsed()
                );
            })
            .expect("failed to spawn backfill thread");
    }

    /// Write the clean-shutdown sentinel so the next startup can skip the
    /// expensive integrity check.
    ///
    /// Skipped while the background integrity check has not passed, so a check
    /// interrupted by a restart runs again on the next startup.
    pub fn mark_clean_shutdown(&self) {
        if !self.integrity_verified() {
            tracing::warn!(
                "integrity check has not completed — leaving shutdown marked unclean so it \
                 re-runs next startup"
            );
            return;
        }
        let db = self.db.lock().expect("mark_clean_shutdown lock");
        mark_clean(&db);
    }

    /// Acquire a read-only connection from the pool.
    ///
    /// Takes the first free connection in pool order, so light load keeps
    /// reusing the same few connections and the rest stay closed (each open
    /// one holds a page cache and its own mmap of the database). Falls back
    /// to blocking on the first slot if all are busy. Connections are opened
    /// lazily on first use.
    fn acquire_reader(&self) -> ReaderGuard<'_> {
        for reader in &self.read_pool {
            if let Some(guard) = reader.try_lock() {
                return ReaderGuard(guard);
            }
        }
        // All readers busy — block on the first one.
        ReaderGuard(self.read_pool[0].lock())
    }

    /// Get a chunk by its blake3 digest (as 32 raw bytes).
    /// Returns `Bytes` for zero-copy handoff to the HTTP layer.
    /// `Bytes::from(vec)` takes ownership without copying.
    pub fn get_chunk_by_digest(
        &self,
        digest: &[u8; 32],
    ) -> color_eyre::Result<Option<bytes::Bytes>> {
        type ChunkLoc = (Option<i32>, Option<u32>, Option<u64>, i64);
        let db = self.acquire_reader();
        let row: Option<ChunkLoc> = db
            .prepare_cached(
                "SELECT zstd_level, pack_id, pack_offset, size FROM chunks WHERE digest = ?1",
            )?
            .query_row(params![digest.as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .ok();
        drop(db);

        match row {
            // Small chunk stored in a pack file.
            Some((_, Some(pack_id), Some(offset), size)) => Ok(self
                .packs
                .read((pack_id, offset), digest, size as usize)?
                .map(bytes::Bytes::from)),
            // On-disk chunk: zstd_level determines how to read.
            Some((zstd_level, ..)) => {
                let path = self.chunk_path(&hex_encode(digest));
                if !path.exists() {
                    return Ok(None);
                }
                let file_bytes = std::fs::read(&path)?;
                if zstd_level.is_some() {
                    // Any non-NULL zstd_level means the file is zstd-compressed.
                    // Zstd frames are self-describing so the level doesn't matter.
                    let decompressed = zstd::bulk::decompress(&file_bytes, CHUNK_MAX as usize * 2)
                        .map_err(|e| {
                            color_eyre::eyre::eyre!(
                                "corrupt zstd chunk {}: {e}",
                                hex_encode(digest)
                            )
                        })?;
                    Ok(Some(bytes::Bytes::from(decompressed)))
                } else {
                    // NULL zstd_level and not packed = incompressible raw file.
                    Ok(Some(bytes::Bytes::from(file_bytes)))
                }
            },
            None => Ok(None),
        }
    }

    /// Check if a chunk exists without reading its data.
    ///
    /// Uses the in-memory bloom filter for fast negative lookups. If the
    /// bloom filter says "maybe", confirms with a real SQLite query.
    pub fn has_chunk(&self, digest: &[u8; 32]) -> color_eyre::Result<bool> {
        // Fast path: bloom filter says definitely not present.
        if !self.bloom_maybe_contains(digest) {
            return Ok(false);
        }
        // Bloom filter says maybe -- confirm with SQLite.
        let db = self.acquire_reader();
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM chunks WHERE digest = ?1)",
            params![digest.as_slice()],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    /// Get the CAS root node for a store path hash.
    pub fn get_root_node(&self, hash: &str) -> color_eyre::Result<Option<CaNode>> {
        let db = self.acquire_reader();
        let mut stmt = db.prepare("SELECT root_node FROM cas_paths WHERE hash = ?1")?;
        let result: Option<Vec<u8>> = stmt.query_row(params![hash], |row| row.get(0)).ok();
        drop(stmt);
        drop(db);

        match result {
            Some(bytes) => Ok(Some(CaNode::decode(bytes.as_slice())?)),
            None => Ok(None),
        }
    }

    /// Walk the Merkle trees for the requested store paths in a single pass,
    /// collecting missing chunks, directory data, and file-to-chunk mappings.
    ///
    /// `have` can be either an exact set of digests (from the flat
    /// `have_chunks` list) or a bloom filter (compact, ~1% FPR).
    pub fn walk_cas_trees(
        &self,
        want_hashes: &[&str],
        have: &ChunkHaveCheck,
    ) -> color_eyre::Result<CasTreeWalkResult> {
        let mut missing_chunks = Vec::new();
        let mut chunk_seen = HashSet::new();
        let mut directories = Vec::new();
        let mut dir_seen = HashSet::new();
        let mut file_mappings: FileChunkMap = Vec::new();
        let mut file_seen = HashSet::new();

        for hash in want_hashes {
            if let Some(root) = self.get_root_node(hash)? {
                self.walk_cas_node(
                    &root,
                    have,
                    &mut chunk_seen,
                    &mut missing_chunks,
                    &mut dir_seen,
                    &mut directories,
                    &mut file_seen,
                    &mut file_mappings,
                )?;
            }
        }

        Ok((missing_chunks, directories, file_mappings))
    }

    /// Store a chunk from an external upload, returning its digest.
    pub fn store_chunk_external(&self, data: &[u8]) -> color_eyre::Result<[u8; 32]> {
        self.store_chunk(data)
    }

    // --- GC methods ---

    /// Checkpoint the WAL to bound its on-disk size. Uses PASSIVE mode so
    /// it never blocks concurrent readers or writers.
    pub fn wal_checkpoint(&self) {
        let Ok(db) = self.db.lock() else { return };
        match db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)") {
            Ok(()) => {},
            Err(e) => tracing::warn!("WAL checkpoint failed: {e}"),
        }
    }

    /// Spawn a background thread that keeps the WAL small.
    ///
    /// SQLite's automatic checkpoints are PASSIVE: they copy pages back into
    /// the database but can't restart the WAL while readers are using it, so
    /// under steady read traffic the WAL file only grows. Every few minutes
    /// this tries a TRUNCATE checkpoint, which waits briefly for readers to
    /// move off the WAL and then empties it.
    pub fn spawn_wal_maintenance(self: &Arc<Self>) {
        const INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);
        let backend = Arc::clone(self);
        std::thread::Builder::new()
            .name("cas-wal".into())
            .spawn(move || {
                // Sleep in short steps so shutdown doesn't wait on this thread.
                let mut slept = std::time::Duration::ZERO;
                while !backend.is_shutting_down() {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    slept += std::time::Duration::from_secs(1);
                    if slept >= INTERVAL {
                        slept = std::time::Duration::ZERO;
                        backend.truncate_wal();
                        backend.close_unused_readers(INTERVAL.as_secs());
                    }
                }
            })
            .expect("failed to spawn WAL maintenance thread");
    }

    /// Close reader connections unused for `max_idle_secs`.
    fn close_unused_readers(&self, max_idle_secs: u64) {
        let closed = self
            .read_pool
            .iter()
            .filter(|reader| reader.close_if_unused_for(max_idle_secs))
            .count();
        if closed > 0 {
            tracing::debug!("Closed {closed} idle reader connections");
        }
    }

    /// Try to checkpoint and truncate the WAL. Holds the write lock while it
    /// runs, so it waits at most 250 ms for readers before giving up until
    /// the next attempt.
    fn truncate_wal(&self) {
        let WalCheckpoint {
            result,
            before,
            after,
        } = self.checkpoint_truncate(250);
        match result {
            Ok(0) => {
                if before > 256 * 1024 * 1024 {
                    tracing::info!("WAL truncated from {before} to {after} bytes");
                }
            },
            Ok(_) => tracing::debug!("WAL checkpoint busy (readers active), WAL is {after} bytes"),
            Err(e) => tracing::warn!("WAL checkpoint failed: {e}"),
        }
        if after > 1024 * 1024 * 1024 {
            tracing::warn!(
                "WAL is {after} bytes and could not be truncated — a long-running reader may be \
                 blocking checkpoints"
            );
        }
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` on the write connection, waiting
    /// up to `busy_ms` for readers to move off the WAL.
    fn checkpoint_truncate(&self, busy_ms: u32) -> WalCheckpoint {
        let wal_path = wal_path(&self.db_path);
        let before = file_len(&wal_path);

        let db = self.db.lock().expect("db lock");
        let result = db
            .execute_batch(&format!("PRAGMA busy_timeout={busy_ms}"))
            .and_then(|()| {
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    row.get::<_, i64>(0)
                })
            });
        let _ = db.execute_batch("PRAGMA busy_timeout=5000");
        drop(db);

        WalCheckpoint {
            result,
            before,
            after: file_len(&wal_path),
        }
    }

    /// `true` once `shutdown` has started.
    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Prepare the database for process exit.
    ///
    /// The process exits without dropping the backend (background threads
    /// hold `Arc`s to it), so SQLite never gets the last-connection close that
    /// would normally checkpoint and delete the WAL. Without this, the WAL
    /// survives every restart, keeps growing, and the next startup has to
    /// rebuild its index by reading the whole file before it can serve.
    ///
    /// This stops background scans, writes the clean-shutdown sentinel,
    /// truncates the WAL, and closes the idle reader connections.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);

        // Long scans (integrity check, bloom builds, stats) hold read
        // snapshots that would make the TRUNCATE checkpoint fail. Requests
        // have drained by now, so cancel whatever is still running.
        if let Some(handle) = self
            .integrity_interrupt
            .lock()
            .expect("integrity interrupt lock")
            .as_ref()
        {
            handle.interrupt();
        }
        for reader in &self.read_pool {
            reader.interrupt();
        }

        self.mark_clean_shutdown();

        let t = Instant::now();
        let WalCheckpoint {
            result,
            before,
            after,
        } = self.checkpoint_truncate(SHUTDOWN_CHECKPOINT_BUSY_MS);
        match result {
            Ok(0) => tracing::info!(
                "WAL checkpointed at shutdown: {before} -> {after} bytes in {:?}",
                t.elapsed()
            ),
            Ok(_) => tracing::warn!(
                "WAL checkpoint at shutdown blocked by readers; WAL left at {after} bytes"
            ),
            Err(e) => tracing::warn!("WAL checkpoint at shutdown failed: {e}"),
        }

        let busy = self
            .read_pool
            .iter()
            .filter(|reader| !reader.close_if_idle())
            .count();
        if busy > 0 {
            tracing::warn!("{busy} reader connection(s) still busy at shutdown");
        }
    }

    /// Update `last_access` for a batch of store path hashes.
    ///
    /// Deduplicates hashes within the batch so each path is updated at most
    /// once per flush, and quantizes timestamps to 1-hour granularity since
    /// LRU eviction doesn't need second-level precision.
    pub fn update_access(&self, hashes: &[String]) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // Quantize to 1-hour granularity.
        let quantized = now - (now % 3600);

        // Deduplicate: each hash only needs one UPDATE per flush.
        let unique: HashSet<&str> = hashes.iter().map(String::as_str).collect();

        let Ok(db) = self.db.lock() else { return };
        if let Ok(tx) = db.unchecked_transaction() {
            for hash in &unique {
                let _ = tx.execute(
                    "UPDATE cas_paths SET last_access = ?1 WHERE hash = ?2",
                    params![quantized as i64, *hash],
                );
            }
            let _ = tx.commit();
        }
    }

    /// Return total bytes stored in chunks (live query, used by GC).
    pub fn total_chunk_bytes(&self) -> color_eyre::Result<u64> {
        let db = self.acquire_reader();
        let total: i64 = db.query_row("SELECT COALESCE(SUM(size), 0) FROM chunks", [], |row| {
            row.get(0)
        })?;
        Ok(total as u64)
    }

    /// Return total number of CAS paths stored (live query, used by GC).
    pub fn total_paths(&self) -> color_eyre::Result<u64> {
        let db = self.acquire_reader();
        let count: i64 = db.query_row("SELECT COUNT(*) FROM cas_paths", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// Compute all aggregate storage stats in a single DB round trip.
    fn compute_stats(&self) -> color_eyre::Result<CacheStats> {
        let db = self.acquire_reader();

        // Stat the packs before the read snapshot starts, so records
        // appended after the stat aren't counted as dead. Records of an
        // upload that hasn't committed yet still are.
        let (pack_files, pack_bytes) = self.packs.disk_usage()?;

        // Single scan of the chunks table for all aggregate stats.
        type I6 = (i64, i64, i64, i64, i64, i64);
        let (chunks, chunk_bytes, disk_bytes, inline_chunks, compressed_chunks, pack_live): I6 = db
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size), 0), COALESCE(SUM(disk_size), 0), \
                 COUNT(pack_id), COUNT(zstd_level), COALESCE(SUM(CASE WHEN pack_id IS NOT NULL \
                 THEN disk_size END), 0) FROM chunks",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?;
        let pack_live = pack_live as u64 + pack_files * PackStore::file_overhead();

        let paths: i64 = db.query_row("SELECT COUNT(*) FROM cas_paths", [], |row| row.get(0))?;
        let nar_size: i64 = db.query_row(
            "SELECT COALESCE(SUM(nar_size), 0) FROM cas_paths",
            [],
            |row| row.get(0),
        )?;
        let unique_files: i64 = db.query_row(
            "SELECT COUNT(DISTINCT file_digest) FROM file_chunks",
            [],
            |row| row.get(0),
        )?;
        let file_chunk_refs: i64 =
            db.query_row("SELECT COUNT(*) FROM file_chunks", [], |row| row.get(0))?;

        Ok(CacheStats {
            paths: paths as u64,
            nar_size: nar_size as u64,
            chunks: chunks as u64,
            chunk_bytes: chunk_bytes as u64,
            unique_files: unique_files as u64,
            file_chunk_refs: file_chunk_refs as u64,
            disk_bytes: disk_bytes as u64,
            inline_chunks: inline_chunks as u64,
            compressed_chunks: compressed_chunks as u64,
            pack_bytes,
            pack_dead_bytes: pack_bytes.saturating_sub(pack_live),
        })
    }

    /// Return cached storage stats, refreshing if older than 5 minutes.
    pub fn cache_stats(&self) -> CacheStats {
        let mut cached = self.stats_cache.lock().expect("stats cache lock");
        if cached.0.elapsed() < CACHE_STATS_TTL {
            return cached.1.clone();
        }
        match self.compute_stats() {
            Ok(stats) => {
                *cached = (Instant::now(), stats.clone());
                stats
            },
            Err(e) => {
                tracing::warn!("Failed to refresh cache stats: {e}");
                cached.1.clone()
            },
        }
    }

    /// Invalidate cached stats so the next call recomputes them.
    pub fn invalidate_stats_cache(&self) {
        let mut cached = self.stats_cache.lock().expect("stats cache lock");
        // Set timestamp to epoch-equivalent so elapsed() > TTL.
        cached.0 = Instant::now() - CACHE_STATS_TTL;
    }

    /// Sizes of the large in-memory structures this backend holds, for
    /// `CacheStatus`. Never blocks: a structure whose lock is held is
    /// reported as busy instead of waited on.
    pub fn memory_components(&self) -> Vec<MemoryComponent> {
        use crate::memstats::{component, limit};

        let mut out = Vec::new();

        // SQLite allocates page cache lazily, up to `cache_size` per
        // connection. Reads inside the mmap window mostly bypass it.
        let (writer_cap, writer_detail) = match self.db.try_lock() {
            Ok(db) => (page_cache_limit(&db), String::new()),
            Err(_) => (None, "busy, assuming default".to_owned()),
        };
        out.push(limit(
            "SQLite writer page cache",
            writer_cap.unwrap_or(WRITER_CACHE_BYTES),
            1,
            writer_detail,
        ));

        let (mut open, mut busy, mut reader_cap) = (0u64, 0u64, 0u64);
        for reader in &self.read_pool {
            match reader.inner.try_lock() {
                Ok(slot) => {
                    if let Some(conn) = slot.as_ref() {
                        open += 1;
                        reader_cap += page_cache_limit(conn).unwrap_or(READER_CACHE_BYTES);
                    }
                },
                // Locked readers are in use, so they are open.
                Err(_) => {
                    open += 1;
                    busy += 1;
                    reader_cap += READER_CACHE_BYTES;
                },
            }
        }
        out.push(limit(
            "SQLite reader page caches",
            reader_cap,
            open,
            format!(
                "{open} of {} connections open, {busy} busy",
                self.read_pool.len()
            ),
        ));

        if let Some(mapped) = crate::memstats::mapped_file(&self.db_path) {
            out.push(component(
                "castore.db mmap (file-backed)",
                mapped.unique,
                0,
                format!(
                    "resident pages of the database, counted once across {} mappings ({} counting \
                     each mapping); reclaimable",
                    mapped.mappings,
                    ekapkgs_ui::format::format_bytes(mapped.rss),
                ),
            ));
        }

        let ready = self.bloom_ready.load(Ordering::Acquire);
        for (name, bloom) in [
            ("chunk bloom filter", &self.chunk_bloom),
            ("path bloom filter", &self.path_bloom),
        ] {
            let (bytes, detail) = match bloom.try_lock() {
                Ok(b) if ready => (b.size_bytes() as u64, String::new()),
                Ok(b) => (b.size_bytes() as u64, "not built yet".to_owned()),
                Err(_) => (0, "busy".to_owned()),
            };
            out.push(component(name, bytes, 0, detail));
        }

        let (entries, bytes, detail) = match self.dir_cache.try_lock() {
            Ok(cache) => {
                // Keys appear in both the map and the LRU order.
                let bytes: usize = cache.map.values().map(|d| d.encoded_len() + 2 * 32).sum();
                (
                    cache.map.len() as u64,
                    bytes as u64,
                    format!("approximate, capacity {}", cache.capacity),
                )
            },
            Err(_) => (0, 0, "busy".to_owned()),
        };
        out.push(component("directory cache", bytes, entries, detail));

        out
    }

    /// Evict a store path and its exclusively-referenced data.
    ///
    /// Uses the `path_files` table for O(1) reference checking instead of
    /// walking all remaining paths' trees. Deletes the `cas_paths` and
    /// `path_files` rows, then removes any file_chunks and chunks that are
    /// no longer referenced. Returns bytes freed from chunk file deletions.
    ///
    /// Directories are left in SQLite (they are small and will be
    /// overwritten naturally on future ingests).
    pub fn evict_path(&self, hash: &str) -> color_eyre::Result<u64> {
        let db = self.db.lock().expect("db lock");
        let tx = db.unchecked_transaction()?;

        // 1. Collect file digests owned by this path from the path_files table.
        let file_digests: Vec<[u8; 32]> = {
            let mut stmt = tx.prepare("SELECT file_digest FROM path_files WHERE path_hash = ?1")?;
            let digests: Vec<[u8; 32]> = stmt
                .query_map(params![hash], |row| {
                    let v: Vec<u8> = row.get(0)?;
                    Ok(v)
                })?
                .filter_map(|r| {
                    let v = r.ok()?;
                    <[u8; 32]>::try_from(v.as_slice()).ok()
                })
                .collect();
            drop(stmt);
            digests
        };

        if file_digests.is_empty() {
            // No path_files rows — path may not exist or may predate the table.
            // Delete the cas_paths row anyway.
            tx.execute("DELETE FROM cas_paths WHERE hash = ?1", params![hash])?;
            tx.execute("DELETE FROM path_files WHERE path_hash = ?1", params![hash])?;
            tx.commit()?;
            return Ok(0);
        }

        // 2. Delete the cas_paths and path_files rows for this path.
        tx.execute("DELETE FROM cas_paths WHERE hash = ?1", params![hash])?;
        tx.execute("DELETE FROM path_files WHERE path_hash = ?1", params![hash])?;

        // 3. For each file digest, check if other paths still reference it. If not, collect its
        //    chunk digests and delete the file_chunks rows.
        let mut chunk_digests_to_check = HashSet::new();
        for file_digest in &file_digests {
            let still_referenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM path_files WHERE file_digest = ?1)",
                params![file_digest.as_slice()],
                |row| row.get(0),
            )?;

            if !still_referenced {
                let mut stmt =
                    tx.prepare("SELECT chunk_digest FROM file_chunks WHERE file_digest = ?1")?;
                let chunks: Vec<Vec<u8>> = stmt
                    .query_map(params![file_digest.as_slice()], |row| row.get(0))?
                    .filter_map(std::result::Result::ok)
                    .collect();
                drop(stmt);

                for chunk_vec in chunks {
                    if let Ok(d) = <[u8; 32]>::try_from(chunk_vec.as_slice()) {
                        chunk_digests_to_check.insert(d);
                    }
                }

                tx.execute(
                    "DELETE FROM file_chunks WHERE file_digest = ?1",
                    params![file_digest.as_slice()],
                )?;
            }
        }

        // 4. For each chunk, check if it's still referenced by any remaining file_chunks row. If
        //    not, delete the chunk from DB and disk.
        let mut bytes_freed: u64 = 0;
        for chunk_digest in &chunk_digests_to_check {
            let still_referenced: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM file_chunks WHERE chunk_digest = ?1)",
                params![chunk_digest.as_slice()],
                |row| row.get(0),
            )?;

            if !still_referenced {
                let size: Option<i64> = tx
                    .query_row(
                        "SELECT size FROM chunks WHERE digest = ?1",
                        params![chunk_digest.as_slice()],
                        |row| row.get(0),
                    )
                    .ok();

                tx.execute(
                    "DELETE FROM chunks WHERE digest = ?1",
                    params![chunk_digest.as_slice()],
                )?;

                if let Some(size) = size {
                    bytes_freed += size as u64;
                }

                // Delete the chunk file from disk.
                let hex = hex_encode(chunk_digest);
                let path = self.chunk_path(&hex);
                let _ = std::fs::remove_file(path);
            }
        }

        tx.commit()?;
        self.invalidate_stats_cache();
        Ok(bytes_freed)
    }

    /// Walk a CaNode tree recursively, collecting all file digests.
    /// Uses the DB connection to load directory contents.
    fn collect_file_digests_from_tree(
        conn: &Connection,
        ca_node: &CaNode,
        file_digests: &mut HashSet<[u8; 32]>,
    ) {
        let Some(node) = ca_node.node.as_ref() else {
            return;
        };

        match node {
            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::File(file) => {
                if let Some(digest) = &file.digest {
                    if let Ok(d) = <[u8; 32]>::try_from(digest.digest.as_slice()) {
                        file_digests.insert(d);
                    }
                }
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Directory(dir) => {
                if let Some(digest) = &dir.digest {
                    if let Ok(d) = <[u8; 32]>::try_from(digest.digest.as_slice()) {
                        // Load directory data from SQLite and recurse.
                        let data: Option<Vec<u8>> = conn
                            .query_row(
                                "SELECT data FROM directories WHERE digest = ?1",
                                params![d.as_slice()],
                                |row| row.get(0),
                            )
                            .ok();

                        if let Some(data) = data {
                            if let Ok(ca_dir) = CaDirectory::decode(data.as_slice()) {
                                for entry in &ca_dir.entries {
                                    if let Some(child) = &entry.node {
                                        Self::collect_file_digests_from_tree(
                                            conn,
                                            child,
                                            file_digests,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Symlink(_) => {},
        }
    }

    /// List paths ordered by last access time (oldest first), for GC.
    pub fn paths_by_access_asc(&self) -> color_eyre::Result<Vec<(String, u64)>> {
        let db = self.acquire_reader();
        let mut stmt =
            db.prepare("SELECT hash, nar_size FROM cas_paths ORDER BY last_access ASC")?;
        let results = stmt
            .query_map([], |row| {
                let hash: String = row.get(0)?;
                let nar_size: i64 = row.get(1)?;
                Ok((hash, nar_size as u64))
            })?
            .filter_map(std::result::Result::ok)
            .collect();
        Ok(results)
    }

    // --- Private helpers ---

    fn chunk_path(&self, hex: &str) -> PathBuf {
        let prefix = &hex[..4.min(hex.len())];
        self.root
            .join("chunks")
            .join(prefix)
            .join(format!("{hex}.chunk"))
    }

    /// Store a single chunk and record it in the database.
    ///
    /// Used for external chunk uploads, outside any other transaction.
    fn store_chunk(&self, data: &[u8]) -> color_eyre::Result<[u8; 32]> {
        let db = self.db.lock().expect("db lock");
        let tx = db.unchecked_transaction()?;
        let digest = self.insert_chunk(&tx, data)?;
        // Pack data must be durable before the row that points at it.
        self.packs.sync()?;
        tx.commit()?;
        Ok(digest)
    }

    /// Store chunk data and insert its `chunks` row using `conn` (usually a
    /// transaction). Small chunks are appended to a pack; larger ones are
    /// written to their own file.
    ///
    /// The caller must call `self.packs.sync()` before committing.
    fn insert_chunk(&self, conn: &Connection, data: &[u8]) -> color_eyre::Result<[u8; 32]> {
        let digest = *blake3::hash(data).as_bytes();

        if data.len() < INLINE_THRESHOLD {
            // Packs are append-only, so check first instead of relying on
            // INSERT OR IGNORE, which would leave a dead record behind.
            if !(self.bloom_maybe_contains(&digest) && chunk_row_exists(conn, &digest)?) {
                let (pack_id, offset) = self.packs.append(&digest, data)?;
                conn.prepare_cached(
                    "INSERT OR IGNORE INTO chunks (digest, size, disk_size, pack_id, pack_offset) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?
                .execute(params![
                    digest.as_slice(),
                    data.len() as i64,
                    (pack::RECORD_OVERHEAD + data.len() as u64) as i64,
                    pack_id,
                    offset as i64,
                ])?;
            }
        } else {
            let (zstd_level, disk_size) = self.write_chunk_file(&digest, data)?;
            conn.prepare_cached(
                "INSERT OR IGNORE INTO chunks (digest, size, zstd_level, disk_size) VALUES (?1, \
                 ?2, ?3, ?4)",
            )?
            .execute(params![
                digest.as_slice(),
                data.len() as i64,
                zstd_level,
                disk_size as i64,
            ])?;
        }
        self.bloom_insert(&digest);
        Ok(digest)
    }

    /// Write a chunk of at least `INLINE_THRESHOLD` bytes to its own file,
    /// returning its zstd level and disk size.
    ///
    /// Chunks are compressed at the configured zstd level. If compression
    /// doesn't reduce size, they are stored raw and marked incompressible
    /// (`zstd_level = NULL`).
    fn write_chunk_file(
        &self,
        digest: &[u8; 32],
        data: &[u8],
    ) -> color_eyre::Result<(Option<i32>, u64)> {
        let hex = hex_encode(digest);
        let path = self.chunk_path(&hex);

        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;

                let (bytes_to_write, zstd_level) = if self.chunk_compression.enabled {
                    let (compressed, level) = self.compress_chunk(data)?;
                    if compressed.len() < data.len() {
                        (compressed, Some(level))
                    } else {
                        // Incompressible: store raw, mark NULL permanently.
                        (data.to_vec(), None)
                    }
                } else {
                    (data.to_vec(), None)
                };

                let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
                tmp.write_all(&bytes_to_write)?;
                match tmp.persist(&path) {
                    Ok(_) => {},
                    Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {},
                    Err(e) => return Err(e.error.into()),
                }

                return Ok((zstd_level, bytes_to_write.len() as u64));
            }
        }

        // File already exists — return current disk size. The actual
        // zstd_level is whatever was set when the chunk was first inserted;
        // INSERT OR IGNORE in the caller preserves it.
        let disk_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Ok((None, disk_size))
    }

    /// Compress chunk data, returning `(compressed_bytes, level_used)`.
    fn compress_chunk(&self, data: &[u8]) -> color_eyre::Result<(Vec<u8>, i32)> {
        let level = self.chunk_compression.level;
        let compressed = zstd::bulk::compress(data, level)
            .map_err(|e| color_eyre::eyre::eyre!("zstd compress failed: {e}"))?;
        Ok((compressed, level))
    }

    /// Load a CaDirectory by its digest, checking the LRU cache first.
    ///
    /// On cache miss, reads from SQLite and verifies the blake3 digest
    /// before inserting into the cache.
    fn load_directory(&self, digest: &[u8; 32]) -> color_eyre::Result<CaDirectory> {
        // Fast path: check the LRU cache.
        if let Ok(mut cache) = self.dir_cache.lock() {
            if let Some(dir) = cache.get(digest) {
                return Ok(dir);
            }
        }

        // Cache miss: read from SQLite.
        let db = self.acquire_reader();
        let data: Vec<u8> = db.query_row(
            "SELECT data FROM directories WHERE digest = ?1",
            params![digest.as_slice()],
            |row| row.get(0),
        )?;
        drop(db);

        // Verify blake3 digest matches stored data to detect corruption.
        let actual = blake3::hash(&data);
        if actual.as_bytes() != digest {
            return Err(color_eyre::eyre::eyre!(
                "directory digest mismatch: expected {}, got {}",
                hex_encode(digest),
                hex_encode(actual.as_bytes()),
            ));
        }

        let dir = CaDirectory::decode(data.as_slice())?;

        // Insert into cache.
        if let Ok(mut cache) = self.dir_cache.lock() {
            cache.insert(*digest, dir.clone());
        }

        Ok(dir)
    }

    /// Store one chunk of an upload outside any transaction and record the
    /// row it needs in `rows`, returning its digest.
    ///
    /// Chunks the store already has are not written again; their rows are
    /// checked again at commit (`commit_ingest`) in case GC removed them in
    /// between. A chunk without a row is written fresh, replacing any orphan
    /// file left by an earlier failed upload.
    fn stage_chunk(&self, data: &[u8], rows: &mut IngestRows) -> color_eyre::Result<[u8; 32]> {
        let digest = *blake3::hash(data).as_bytes();
        if !rows.seen_chunks.insert(digest) {
            return Ok(digest);
        }
        if self.has_chunk(&digest)? {
            rows.existing_chunks.push(digest);
            return Ok(digest);
        }
        let size = data.len() as u64;
        let chunk = if data.len() < INLINE_THRESHOLD {
            let (pack_id, offset) = self.packs.append(&digest, data)?;
            NewChunk {
                digest,
                size,
                zstd_level: None,
                disk_size: pack::RECORD_OVERHEAD + size,
                pack: Some((pack_id, offset)),
            }
        } else {
            let (zstd_level, disk_size) = self.write_new_chunk_file(&digest, data)?;
            NewChunk {
                digest,
                size,
                zstd_level,
                disk_size,
                pack: None,
            }
        };
        rows.new_chunks.push(chunk);
        Ok(digest)
    }

    /// Write a chunk of at least `INLINE_THRESHOLD` bytes to its own file,
    /// replacing any file already there, and return its zstd level (`None`
    /// when stored raw) and disk size.
    fn write_new_chunk_file(
        &self,
        digest: &[u8; 32],
        data: &[u8],
    ) -> color_eyre::Result<(Option<i32>, u64)> {
        let path = self.chunk_path(&hex_encode(digest));
        let parent = path
            .parent()
            .ok_or_else(|| color_eyre::eyre::eyre!("chunk path has no parent"))?;
        std::fs::create_dir_all(parent)?;

        let compressed = if self.chunk_compression.enabled {
            let (compressed, level) = self.compress_chunk(data)?;
            (compressed.len() < data.len()).then_some((compressed, level))
        } else {
            None
        };
        let (bytes, zstd_level) = match &compressed {
            Some((c, level)) => (c.as_slice(), Some(*level)),
            None => (data, None),
        };

        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(bytes)?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok((zstd_level, bytes.len() as u64))
    }

    /// Insert the rows staged by a streaming ingest and the path's metadata
    /// in one transaction. Only this part holds the write lock.
    fn commit_ingest(
        &self,
        hash: &str,
        root_node: &CaNode,
        rows: &IngestRows,
        nar_hash: &str,
        nar_size: u64,
    ) -> color_eyre::Result<()> {
        let db = self.db.lock().expect("db lock");
        let tx = db.unchecked_transaction()?;

        // GC may have evicted a chunk this upload reused after it was looked
        // up. Its data is gone, so fail and let the client retry.
        for digest in &rows.existing_chunks {
            if !chunk_row_exists(&tx, digest)? {
                color_eyre::eyre::bail!(
                    "chunk {} was garbage-collected during the upload; retry the upload",
                    hex_encode(digest)
                );
            }
        }

        {
            let mut insert_packed = tx.prepare_cached(
                "INSERT OR IGNORE INTO chunks (digest, size, disk_size, pack_id, pack_offset) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut insert_file = tx.prepare_cached(
                "INSERT OR IGNORE INTO chunks (digest, size, zstd_level, disk_size) VALUES (?1, \
                 ?2, ?3, ?4)",
            )?;
            for c in &rows.new_chunks {
                match c.pack {
                    Some((pack_id, offset)) => insert_packed.execute(params![
                        c.digest.as_slice(),
                        c.size as i64,
                        c.disk_size as i64,
                        pack_id,
                        offset as i64,
                    ])?,
                    None => insert_file.execute(params![
                        c.digest.as_slice(),
                        c.size as i64,
                        c.zstd_level,
                        c.disk_size as i64,
                    ])?,
                };
            }

            let mut insert_file_chunk = tx.prepare_cached(
                "INSERT OR IGNORE INTO file_chunks (file_digest, chunk_index, chunk_digest, \
                 chunk_size) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let mut insert_path_file = tx.prepare_cached(
                "INSERT OR IGNORE INTO path_files (path_hash, file_digest) VALUES (?1, ?2)",
            )?;
            for (file_digest, chunks) in &rows.files {
                for (i, (chunk_digest, chunk_size)) in chunks.iter().enumerate() {
                    insert_file_chunk.execute(params![
                        file_digest.as_slice(),
                        i as i64,
                        chunk_digest.as_slice(),
                        *chunk_size as i64,
                    ])?;
                }
                // Record which file digests this path references for O(1)
                // GC eviction.
                insert_path_file.execute(params![hash, file_digest.as_slice()])?;
            }

            let mut insert_dir = tx.prepare_cached(
                "INSERT OR IGNORE INTO directories (digest, data) VALUES (?1, ?2)",
            )?;
            for (digest, data) in &rows.directories {
                insert_dir.execute(params![digest.as_slice(), data])?;
            }
        }

        // If metadata already exists (put_narinfo was called first), update it
        // with the actual root node. Otherwise, store minimal metadata.
        if let Some(existing) = Self::load_metadata_with_conn(&tx, hash)? {
            // The narinfo came first: the NAR must be the one it describes,
            // or we'd serve a narinfo whose NarHash doesn't match its NAR.
            let actual = format!("sha256:{nar_hash}");
            if !same_nar(&existing.nar_hash, existing.nar_size, &actual, nar_size) {
                color_eyre::eyre::bail!(
                    "NAR for {hash} does not match its narinfo: narinfo has {} ({} bytes), \
                     uploaded NAR is {actual} ({nar_size} bytes)",
                    existing.nar_hash,
                    existing.nar_size,
                );
            }
            Self::store_metadata_with_conn(&tx, hash, &existing, root_node)?;
        } else {
            let placeholder_info = NarInfo {
                store_path: String::new(),
                url: format!("nar/{hash}.nar"),
                compression: "none".to_owned(),
                file_hash: format!("sha256:{nar_hash}"),
                file_size: nar_size,
                nar_hash: format!("sha256:{nar_hash}"),
                nar_size,
                references: Vec::new(),
                deriver: None,
                signatures: Vec::new(),
                ca: None,
            };
            Self::store_metadata_with_conn(&tx, hash, &placeholder_info, root_node)?;
        }

        // Pack data must be durable before the rows that point at it.
        self.packs.sync()?;
        tx.commit()?;
        drop(db);

        for c in &rows.new_chunks {
            self.bloom_insert(&c.digest);
        }
        self.path_bloom_insert(hash);
        self.invalidate_stats_cache();
        Ok(())
    }

    /// Reconstruct a NarNode tree from a CaNode root.
    ///
    /// Superseded by `write_nar_streaming()` + `ChunkReader` for production
    /// use. Retained for potential future use and test convenience.
    #[allow(dead_code)]
    fn reconstruct_node(&self, ca_node: &CaNode) -> color_eyre::Result<NarNode> {
        let node = ca_node
            .node
            .as_ref()
            .ok_or_else(|| color_eyre::eyre::eyre!("CaNode has no node variant"))?;

        match node {
            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::File(file) => {
                let digest = file
                    .digest
                    .as_ref()
                    .ok_or_else(|| color_eyre::eyre::eyre!("CaFileNode missing digest"))?;
                let file_digest: [u8; 32] = digest
                    .digest
                    .as_slice()
                    .try_into()
                    .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;

                // Read file chunks and reassemble.
                let data = self.read_file_data(&file_digest)?;

                Ok(NarNode::Regular {
                    executable: file.executable,
                    data,
                })
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Directory(dir) => {
                let digest = dir
                    .digest
                    .as_ref()
                    .ok_or_else(|| color_eyre::eyre::eyre!("CaDirectoryNode missing digest"))?;
                let dir_digest: [u8; 32] = digest
                    .digest
                    .as_slice()
                    .try_into()
                    .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;

                let ca_dir = self.load_directory(&dir_digest)?;
                let mut entries = Vec::new();

                for ca_entry in &ca_dir.entries {
                    let child = ca_entry
                        .node
                        .as_ref()
                        .ok_or_else(|| color_eyre::eyre::eyre!("directory entry missing node"))?;
                    let child_node = self.reconstruct_node(child)?;
                    entries.push(NarDirectoryEntry {
                        name: ca_entry.name.clone(),
                        node: child_node,
                    });
                }

                entries.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(NarNode::Directory { entries })
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Symlink(symlink) => {
                Ok(NarNode::Symlink {
                    target: symlink.target.clone(),
                })
            },
        }
    }

    /// Read a file's data by reading and concatenating its chunks.
    fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>> {
        let db = self.acquire_reader();
        let mut stmt = db.prepare(
            "SELECT chunk_digest, chunk_size FROM file_chunks WHERE file_digest = ?1 ORDER BY \
             chunk_index",
        )?;
        let chunks: Vec<(Vec<u8>, i64)> = stmt
            .query_map(params![file_digest.as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        drop(db);

        let mut data = Vec::new();
        for (chunk_digest_vec, _size) in chunks {
            let chunk_digest: [u8; 32] = chunk_digest_vec
                .as_slice()
                .try_into()
                .map_err(|_| color_eyre::eyre::eyre!("invalid chunk digest length"))?;
            let chunk_data = self.get_chunk_by_digest(&chunk_digest)?.ok_or_else(|| {
                color_eyre::eyre::eyre!("missing chunk {}", hex_encode(&chunk_digest))
            })?;
            data.extend_from_slice(&chunk_data);
        }

        Ok(data)
    }

    /// Recursively walk a CaNode tree, collecting all three result sets
    /// (missing chunks, directories, file-chunk mappings) in a single pass.
    #[allow(clippy::too_many_arguments)]
    fn walk_cas_node(
        &self,
        ca_node: &CaNode,
        have: &ChunkHaveCheck,
        chunk_seen: &mut HashSet<[u8; 32]>,
        missing_chunks: &mut Vec<ChunkMeta>,
        dir_seen: &mut HashSet<[u8; 32]>,
        directories: &mut Vec<([u8; 32], CaDirectory)>,
        file_seen: &mut HashSet<[u8; 32]>,
        file_mappings: &mut FileChunkMap,
    ) -> color_eyre::Result<()> {
        let Some(node) = ca_node.node.as_ref() else {
            return Ok(());
        };

        match node {
            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::File(file) => {
                let Some(digest) = file.digest.as_ref() else {
                    return Ok(());
                };
                let Ok(file_digest): Result<[u8; 32], _> = digest.digest.as_slice().try_into()
                else {
                    return Ok(());
                };

                if file_seen.insert(file_digest) {
                    // Query file chunks once for both missing-chunk and mapping collection.
                    let db = self.acquire_reader();
                    let mut stmt = db.prepare(
                        "SELECT chunk_digest, chunk_size FROM file_chunks WHERE file_digest = ?1 \
                         ORDER BY chunk_index",
                    )?;
                    let chunks: Vec<([u8; 32], u64)> = stmt
                        .query_map(params![file_digest.as_slice()], |row| {
                            let digest_vec: Vec<u8> = row.get(0)?;
                            let size: i64 = row.get(1)?;
                            Ok((digest_vec, size as u64))
                        })?
                        .filter_map(|r| {
                            let (dv, sz) = r.ok()?;
                            let d: [u8; 32] = dv.as_slice().try_into().ok()?;
                            Some((d, sz))
                        })
                        .collect();
                    drop(stmt);
                    drop(db);

                    // Collect missing chunks (those not in the client's have set).
                    for &(chunk_digest, chunk_size) in &chunks {
                        if !have.contains(&chunk_digest) && chunk_seen.insert(chunk_digest) {
                            missing_chunks.push(ChunkMeta {
                                digest: Some(B3Digest {
                                    digest: chunk_digest.to_vec(),
                                }),
                                size: chunk_size,
                            });
                        }
                    }

                    // Collect the file-to-chunk mapping.
                    if !chunks.is_empty() {
                        file_mappings.push((file_digest, chunks));
                    }
                }
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Directory(dir) => {
                let Some(digest) = dir.digest.as_ref() else {
                    return Ok(());
                };
                let Ok(dir_digest): Result<[u8; 32], _> = digest.digest.as_slice().try_into()
                else {
                    return Ok(());
                };

                if dir_seen.insert(dir_digest) {
                    if let Ok(ca_dir) = self.load_directory(&dir_digest) {
                        // Recurse into children before adding this directory.
                        for entry in &ca_dir.entries {
                            if let Some(child) = &entry.node {
                                self.walk_cas_node(
                                    child,
                                    have,
                                    chunk_seen,
                                    missing_chunks,
                                    dir_seen,
                                    directories,
                                    file_seen,
                                    file_mappings,
                                )?;
                            }
                        }
                        directories.push((dir_digest, ca_dir));
                    }
                }
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Symlink(_) => {
                // Symlinks have no chunks, directories, or file mappings.
            },
        }

        Ok(())
    }

    /// Store narinfo metadata in SQLite for a store path.
    fn store_metadata(
        &self,
        hash: &str,
        narinfo: &NarInfo,
        root_node: &CaNode,
    ) -> color_eyre::Result<()> {
        let db = self.db.lock().expect("db lock");
        Self::store_metadata_with_conn(&db, hash, narinfo, root_node)?;
        self.path_bloom_insert(hash);
        Ok(())
    }

    /// Store narinfo metadata using an existing connection (for use inside
    /// transactions).
    fn store_metadata_with_conn(
        conn: &Connection,
        hash: &str,
        narinfo: &NarInfo,
        root_node: &CaNode,
    ) -> color_eyre::Result<()> {
        let root_bytes = root_node.encode_to_vec();
        let refs = narinfo
            .references
            .iter()
            .map(|r| r.rsplit('/').next().unwrap_or(r.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        let sigs = narinfo.signatures.join("\n");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        conn.execute(
            "INSERT OR REPLACE INTO cas_paths (hash, store_path, nar_hash, nar_size, root_node, \
             references_, signatures, ca, deriver, added_at, last_access) VALUES (?1, ?2, ?3, ?4, \
             ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                hash,
                narinfo.store_path,
                narinfo.nar_hash,
                narinfo.nar_size as i64,
                root_bytes,
                refs,
                sigs,
                narinfo.ca.as_deref().unwrap_or(""),
                narinfo.deriver.as_deref().unwrap_or(""),
                now as i64,
                now as i64,
            ],
        )?;

        Ok(())
    }

    /// Adjust narinfo fields when NAR compression is enabled: set the URL
    /// to `.nar.zst` and `Compression` to `zstd`.
    fn apply_nar_compression(&self, ni: &mut NarInfo, hash: &str) {
        if self.compress_nars {
            ni.url = format!("nar/{hash}.nar.zst");
            ni.compression = "zstd".to_owned();
        }
    }

    /// Load narinfo metadata from SQLite.
    fn load_metadata(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        let db = self.acquire_reader();
        let mut ni = Self::load_metadata_with_conn(&db, hash)?;
        if let Some(ref mut narinfo) = ni {
            self.apply_nar_compression(narinfo, hash);
        }
        Ok(ni)
    }

    /// Load narinfo metadata using an existing connection (for use inside
    /// transactions).
    fn load_metadata_with_conn(
        conn: &Connection,
        hash: &str,
    ) -> color_eyre::Result<Option<NarInfo>> {
        let mut stmt = conn.prepare(
            "SELECT store_path, nar_hash, nar_size, references_, signatures, ca, deriver FROM \
             cas_paths WHERE hash = ?1",
        )?;

        let result = stmt
            .query_row(params![hash], |row| {
                let store_path: String = row.get(0)?;
                let nar_hash: String = row.get(1)?;
                let nar_size: i64 = row.get(2)?;
                let refs_str: String = row.get(3)?;
                let sigs_str: String = row.get(4)?;
                let ca: String = row.get(5)?;
                let deriver: String = row.get(6)?;
                Ok((
                    store_path, nar_hash, nar_size, refs_str, sigs_str, ca, deriver,
                ))
            })
            .ok();

        let Some((store_path, nar_hash, nar_size, refs_str, sigs_str, ca, deriver)) = result else {
            return Ok(None);
        };

        let references: Vec<String> = if refs_str.is_empty() {
            Vec::new()
        } else {
            refs_str.split(' ').map(String::from).collect()
        };

        let signatures: Vec<String> = if sigs_str.is_empty() {
            Vec::new()
        } else {
            sigs_str.split('\n').map(String::from).collect()
        };

        Ok(Some(NarInfo {
            store_path,
            url: format!("nar/{hash}.nar"),
            compression: "none".to_owned(),
            file_hash: String::new(),
            file_size: 0,
            nar_hash,
            nar_size: nar_size as u64,
            references,
            deriver: if deriver.is_empty() {
                None
            } else {
                Some(deriver)
            },
            signatures,
            ca: if ca.is_empty() { None } else { Some(ca) },
        }))
    }
}

impl CastoreBackend {
    /// Batch-load narinfo metadata for multiple hashes using SQL IN clause.
    ///
    /// Chunks the query into batches of 500 to stay within SQLite's variable
    /// limit. Returns `(available, unavailable)`.
    #[allow(clippy::type_complexity)]
    fn batch_load_metadata(
        &self,
        hashes: &[String],
    ) -> color_eyre::Result<(Vec<(String, NarInfo)>, Vec<String>)> {
        const BATCH_SIZE: usize = 500;

        let mut available = Vec::new();
        let mut found_set = HashSet::with_capacity(hashes.len());

        for chunk in hashes.chunks(BATCH_SIZE) {
            let placeholders: String = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT hash, store_path, nar_hash, nar_size, references_, signatures, ca, \
                 deriver FROM cas_paths WHERE hash IN ({placeholders})"
            );

            let db = self.acquire_reader();
            let mut stmt = db.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::types::ToSql> = chunk
                .iter()
                .map(|h| h as &dyn rusqlite::types::ToSql)
                .collect();
            let rows = stmt.query_map(params.as_slice(), |row| {
                let hash: String = row.get(0)?;
                let store_path: String = row.get(1)?;
                let nar_hash: String = row.get(2)?;
                let nar_size: i64 = row.get(3)?;
                let refs_str: String = row.get(4)?;
                let sigs_str: String = row.get(5)?;
                let ca: String = row.get(6)?;
                let deriver: String = row.get(7)?;
                Ok((
                    hash, store_path, nar_hash, nar_size, refs_str, sigs_str, ca, deriver,
                ))
            })?;

            for row in rows {
                let (hash, store_path, nar_hash, nar_size, refs_str, sigs_str, ca, deriver) = row?;

                let references: Vec<String> = if refs_str.is_empty() {
                    Vec::new()
                } else {
                    refs_str.split(' ').map(String::from).collect()
                };

                let signatures: Vec<String> = if sigs_str.is_empty() {
                    Vec::new()
                } else {
                    sigs_str.split('\n').map(String::from).collect()
                };

                let mut ni = NarInfo {
                    store_path,
                    url: format!("nar/{hash}.nar"),
                    compression: "none".to_owned(),
                    file_hash: String::new(),
                    file_size: 0,
                    nar_hash,
                    nar_size: nar_size as u64,
                    references,
                    deriver: if deriver.is_empty() {
                        None
                    } else {
                        Some(deriver)
                    },
                    signatures,
                    ca: if ca.is_empty() { None } else { Some(ca) },
                };
                self.apply_nar_compression(&mut ni, &hash);

                found_set.insert(hash.clone());
                available.push((hash, ni));
            }
        }

        let unavailable: Vec<String> = hashes
            .iter()
            .filter(|h| !found_set.contains(h.as_str()))
            .cloned()
            .collect();

        Ok((available, unavailable))
    }
}

impl CastoreBackend {
    /// Build both bloom filters from the database and start using them.
    fn rebuild_blooms(&self) {
        let chunk_bloom = self.build_chunk_bloom();
        let path_bloom = self.build_path_bloom();
        // Shutdown interrupts the scans, leaving the filters incomplete. An
        // incomplete filter gives false negatives, so never install one.
        if self.is_shutting_down() {
            return;
        }
        *self.chunk_bloom.lock().expect("chunk bloom lock") = chunk_bloom;
        *self.path_bloom.lock().expect("path bloom lock") = path_bloom;
        self.bloom_ready.store(true, Ordering::Release);
    }

    /// Populate a bloom filter with all chunk digests currently in the database.
    fn build_chunk_bloom(&self) -> BloomFilter {
        let t = Instant::now();
        let db = self.acquire_reader();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))
            .unwrap_or(0);

        let mut bloom = BloomFilter::with_fpr((count as usize).max(1024), 0.001);

        let Ok(mut stmt) = db.prepare("SELECT digest FROM chunks") else {
            return bloom;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let digest: Vec<u8> = row.get(0)?;
            Ok(digest)
        }) else {
            return bloom;
        };

        let mut loaded = 0u64;
        for digest_vec in rows.flatten() {
            if let Ok(d) = <[u8; 32]>::try_from(digest_vec.as_slice()) {
                bloom.insert(&d);
                loaded += 1;
            }
        }

        tracing::info!(
            "Built chunk bloom filter with {loaded} entries ({} bytes) in {:?}",
            bloom.size_bytes(),
            t.elapsed()
        );
        bloom
    }

    /// Build a bloom filter from all store path hashes in cas_paths.
    fn build_path_bloom(&self) -> BloomFilter {
        let t = Instant::now();
        let db = self.acquire_reader();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM cas_paths", [], |row| row.get(0))
            .unwrap_or(0);

        let mut bloom = BloomFilter::with_fpr((count as usize).max(1024), 0.001);

        let Ok(mut stmt) = db.prepare("SELECT hash FROM cas_paths") else {
            return bloom;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let hash: String = row.get(0)?;
            Ok(hash)
        }) else {
            return bloom;
        };

        let mut loaded = 0u64;
        for hash in rows.flatten() {
            let digest = blake3::hash(hash.as_bytes());
            bloom.insert(digest.as_bytes());
            loaded += 1;
        }

        tracing::info!(
            "Built path bloom filter with {loaded} entries ({} bytes) in {:?}",
            bloom.size_bytes(),
            t.elapsed()
        );
        bloom
    }

    /// Insert a path hash into the path bloom filter.
    fn path_bloom_insert(&self, hash: &str) {
        if let Ok(mut bloom) = self.path_bloom.lock() {
            let digest = blake3::hash(hash.as_bytes());
            bloom.insert(digest.as_bytes());
        }
    }

    /// Check the path bloom filter. Returns false if the path is
    /// definitely not present, true if it might be.
    ///
    /// While bloom warmup is in progress, always returns `true` (fall
    /// through to SQLite) to avoid false negatives.
    fn path_bloom_maybe_contains(&self, hash: &str) -> bool {
        if !self.bloom_ready.load(Ordering::Acquire) {
            return true;
        }
        match self.path_bloom.lock() {
            Ok(bloom) => {
                let digest = blake3::hash(hash.as_bytes());
                bloom.maybe_contains(digest.as_bytes())
            },
            Err(_) => true,
        }
    }

    /// Insert a digest into the chunk bloom filter.
    pub fn bloom_insert(&self, digest: &[u8; 32]) {
        if let Ok(mut bloom) = self.chunk_bloom.lock() {
            bloom.insert(digest);
        }
    }

    /// Check the bloom filter for a chunk digest.
    ///
    /// While bloom warmup is in progress, always returns `true` (fall
    /// through to SQLite) to avoid false negatives.
    pub fn bloom_maybe_contains(&self, digest: &[u8; 32]) -> bool {
        if !self.bloom_ready.load(Ordering::Acquire) {
            return true;
        }
        match self.chunk_bloom.lock() {
            Ok(bloom) => bloom.maybe_contains(digest),
            Err(_) => true,
        }
    }
}

impl StorageBackend for CastoreBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn has_narinfo(&self, hash: &str) -> color_eyre::Result<bool> {
        // Fast path: bloom filter says definitely not present.
        if !self.path_bloom_maybe_contains(hash) {
            return Ok(false);
        }
        let db = self.acquire_reader();
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cas_paths WHERE hash = ?1)",
            params![hash],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    fn get_narinfo(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        self.load_metadata(hash)
    }

    #[allow(clippy::type_complexity)]
    fn batch_get_narinfo(
        &self,
        hashes: &[String],
    ) -> color_eyre::Result<(Vec<(String, NarInfo)>, Vec<String>)> {
        self.batch_load_metadata(hashes)
    }

    fn get_narinfo_text(&self, hash: &str) -> color_eyre::Result<Option<String>> {
        Ok(self.load_metadata(hash)?.map(|ni| ni.to_narinfo_string()))
    }

    fn get_nar(&self, file_path: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        // Size the buffer up front: growing it by doubling briefly holds up
        // to three times the NAR. Compressed output is smaller than
        // `nar_size`, so only reserve for uncompressed NARs.
        let filename = file_path.rsplit('/').next().unwrap_or(file_path);
        let hash = filename.split('.').next().unwrap_or(filename);
        let capacity = if self.compress_nars {
            0
        } else {
            self.load_metadata(hash)?
                .map_or(0, |ni| ni.nar_size.min(GET_NAR_MAX_RESERVE) as usize)
        };
        let mut buf = Vec::with_capacity(capacity);
        if self.write_nar_to(file_path, &mut buf)? {
            Ok(Some(buf))
        } else {
            Ok(None)
        }
    }

    fn write_nar_to(
        &self,
        file_path: &str,
        w: &mut dyn std::io::Write,
    ) -> color_eyre::Result<bool> {
        // Extract hash from NAR file path (e.g., "nar/abc123.nar" or
        // "nar/abc123.nar.zst").
        let filename = file_path.rsplit('/').next().unwrap_or(file_path);
        let hash = filename.split('.').next().unwrap_or(filename);

        let Some(root_node) = self.get_root_node(hash)? else {
            return Ok(false);
        };

        if self.compress_nars {
            let encoder = zstd::Encoder::new(w, self.chunk_compression.level)?;
            let mut bw = std::io::BufWriter::with_capacity(256 * 1024, encoder);
            write_nar_streaming(&mut bw, &root_node, self)?;
            let encoder = bw
                .into_inner()
                .map_err(|e| color_eyre::eyre::eyre!("flush error: {}", e.error()))?;
            encoder.finish()?;
        } else {
            let mut bw = std::io::BufWriter::with_capacity(256 * 1024, w);
            write_nar_streaming(&mut bw, &root_node, self)?;
            bw.flush()?;
        }
        Ok(true)
    }

    fn put_narinfo(&self, hash: &str, content: &str) -> color_eyre::Result<bool> {
        let narinfo = NarInfo::parse(content)
            .ok_or_else(|| color_eyre::eyre::eyre!("invalid narinfo content"))?;

        // Check if we already have CAS data for this path. If so, just update metadata.
        let db = self.acquire_reader();
        let has_root: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cas_paths WHERE hash = ?1)",
            params![hash],
            |row| row.get(0),
        )?;
        drop(db);

        if has_root {
            // Update metadata only — CAS data already exists (from put_nar).
            if let Some(root_node) = self.get_root_node(hash)? {
                // If the NAR is already ingested, the stored hash and size
                // were measured from it; the new narinfo must agree.
                if root_node.node.is_some() {
                    let db = self.acquire_reader();
                    let existing = Self::load_metadata_with_conn(&db, hash)?;
                    drop(db);
                    if let Some(existing) = existing {
                        if !same_nar(
                            &existing.nar_hash,
                            existing.nar_size,
                            &narinfo.nar_hash,
                            narinfo.nar_size,
                        ) {
                            color_eyre::eyre::bail!(
                                "narinfo for {hash} does not match the stored NAR: narinfo has {} \
                                 ({} bytes), stored NAR is {} ({} bytes)",
                                narinfo.nar_hash,
                                narinfo.nar_size,
                                existing.nar_hash,
                                existing.nar_size,
                            );
                        }
                    }
                }
                self.store_metadata(hash, &narinfo, &root_node)?;
            }
        } else {
            // No CAS data yet — store metadata with an empty root node.
            // The NAR will be ingested when put_nar is called.
            // For now, create a placeholder.
            let placeholder = CaNode { node: None };
            self.store_metadata(hash, &narinfo, &placeholder)?;
        }

        Ok(true)
    }

    fn put_nar(&self, file_path: &str, data: &[u8]) -> color_eyre::Result<bool> {
        self.put_nar_from(file_path, &mut &*data)
    }

    /// Ingest a NAR as it is read, so memory use doesn't depend on its size.
    ///
    /// Files are chunked as they stream in; chunk files and pack records are
    /// written straight away (idempotent, outside any transaction). Only the
    /// rows (about 100 bytes per chunk) are kept, and they are inserted in one
    /// transaction at the end, so the write lock isn't held while chunking,
    /// compressing or waiting on the network. A failed upload leaves only
    /// orphan chunk data behind, never inconsistent rows.
    fn put_nar_from(
        &self,
        file_path: &str,
        reader: &mut dyn std::io::Read,
    ) -> color_eyre::Result<bool> {
        let filename = file_path.rsplit('/').next().unwrap_or(file_path);
        let hash = filename.split('.').next().unwrap_or(filename);

        let mut reader = HashingReader::new(reader);
        let mut ingest = CasIngest {
            backend: self,
            rows: IngestRows::default(),
        };
        let root_node = parse_nar_stream(&mut reader, &mut ingest)?;
        // Trailing bytes after the root object are allowed (and hashed, as
        // they are part of what was uploaded).
        std::io::copy(&mut reader, &mut std::io::sink())?;
        let (nar_hash, nar_size) = reader.finish();

        self.commit_ingest(hash, &root_node, &ingest.rows, &nar_hash, nar_size)?;
        Ok(true)
    }

    fn supports_cas(&self) -> bool {
        true
    }

    fn get_chunk(&self, digest: &[u8]) -> color_eyre::Result<Option<bytes::Bytes>> {
        let d: [u8; 32] = digest
            .try_into()
            .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;
        self.get_chunk_by_digest(&d)
    }

    fn has_chunk(&self, digest: &[u8]) -> color_eyre::Result<bool> {
        let d: [u8; 32] = digest
            .try_into()
            .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;
        CastoreBackend::has_chunk(self, &d)
    }

    fn get_cas_root(&self, hash: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        Ok(self.get_root_node(hash)?.map(|n| n.encode_to_vec()))
    }

    fn on_shutdown(&self) {
        self.shutdown();
    }
}

impl ChunkReader for CastoreBackend {
    fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>> {
        self.read_file_data(file_digest)
    }

    /// Stream file data chunk-by-chunk directly to the writer.
    ///
    /// Each chunk is read, decompressed, written, and immediately freed —
    /// only one chunk (up to 256 KiB) is in memory at a time instead of
    /// the entire file.
    fn write_file_data_to(
        &self,
        file_digest: &[u8; 32],
        w: &mut dyn std::io::Write,
    ) -> color_eyre::Result<()> {
        let db = self.acquire_reader();
        let mut stmt = db.prepare(
            "SELECT chunk_digest FROM file_chunks WHERE file_digest = ?1 ORDER BY chunk_index",
        )?;
        let chunk_digests: Vec<[u8; 32]> = stmt
            .query_map(params![file_digest.as_slice()], |row| {
                let v: Vec<u8> = row.get(0)?;
                Ok(v)
            })?
            .filter_map(|r| {
                let v = r.ok()?;
                <[u8; 32]>::try_from(v.as_slice()).ok()
            })
            .collect();
        drop(stmt);
        drop(db);

        for chunk_digest in &chunk_digests {
            let chunk_data = self.get_chunk_by_digest(chunk_digest)?.ok_or_else(|| {
                color_eyre::eyre::eyre!("missing chunk {}", hex_encode(chunk_digest))
            })?;
            w.write_all(&chunk_data)?;
        }

        Ok(())
    }

    fn load_directory(
        &self,
        digest: &[u8; 32],
    ) -> color_eyre::Result<ekapkgs_protocol::ekapkgs::v1::CaDirectory> {
        self.load_directory(digest)
    }
}

/// Delegate all `StorageBackend` methods to the inner `CastoreBackend` so
/// an `Arc<CastoreBackend>` can be stored in `Box<dyn StorageBackend>` while
/// the GC loop holds a clone of the same `Arc`.
impl StorageBackend for std::sync::Arc<CastoreBackend> {
    fn as_any(&self) -> &dyn std::any::Any {
        // Return the inner CastoreBackend so downcast_ref works.
        &**self
    }

    fn has_narinfo(&self, hash: &str) -> color_eyre::Result<bool> {
        (**self).has_narinfo(hash)
    }

    fn get_narinfo(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        (**self).get_narinfo(hash)
    }

    #[allow(clippy::type_complexity)]
    fn batch_get_narinfo(
        &self,
        hashes: &[String],
    ) -> color_eyre::Result<(Vec<(String, NarInfo)>, Vec<String>)> {
        (**self).batch_get_narinfo(hashes)
    }

    fn get_narinfo_text(&self, hash: &str) -> color_eyre::Result<Option<String>> {
        (**self).get_narinfo_text(hash)
    }

    fn get_nar(&self, file_path: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        (**self).get_nar(file_path)
    }

    fn write_nar_to(
        &self,
        file_path: &str,
        w: &mut dyn std::io::Write,
    ) -> color_eyre::Result<bool> {
        (**self).write_nar_to(file_path, w)
    }

    fn put_narinfo(&self, hash: &str, content: &str) -> color_eyre::Result<bool> {
        (**self).put_narinfo(hash, content)
    }

    fn put_nar(&self, file_path: &str, data: &[u8]) -> color_eyre::Result<bool> {
        (**self).put_nar(file_path, data)
    }

    fn put_nar_from(
        &self,
        file_path: &str,
        reader: &mut dyn std::io::Read,
    ) -> color_eyre::Result<bool> {
        (**self).put_nar_from(file_path, reader)
    }

    fn supports_cas(&self) -> bool {
        (**self).supports_cas()
    }

    fn get_chunk(&self, digest: &[u8]) -> color_eyre::Result<Option<bytes::Bytes>> {
        (**self).get_chunk(digest)
    }

    fn has_chunk(&self, digest: &[u8]) -> color_eyre::Result<bool> {
        let d: [u8; 32] = digest
            .try_into()
            .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;
        CastoreBackend::has_chunk(self, &d)
    }

    fn get_cas_root(&self, hash: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        (**self).get_cas_root(hash)
    }

    fn on_shutdown(&self) {
        (**self).on_shutdown();
    }
}

/// A chunk written by a streaming ingest whose row is inserted at commit.
struct NewChunk {
    digest: [u8; 32],
    size: u64,
    zstd_level: Option<i32>,
    disk_size: u64,
    /// `(pack_id, offset)` for chunks stored in a pack.
    pack: Option<(u32, u64)>,
}

/// Rows staged by a streaming ingest (`put_nar_from`), inserted in one
/// transaction by `commit_ingest`.
#[derive(Default)]
struct IngestRows {
    /// Chunks already in this ingest, so each is staged once.
    seen_chunks: HashSet<[u8; 32]>,
    /// Chunks the store already had; re-checked at commit.
    existing_chunks: Vec<[u8; 32]>,
    /// Chunks written by this ingest.
    new_chunks: Vec<NewChunk>,
    /// Each distinct file digest with its ordered `(chunk, size)` list.
    files: FileChunkMap,
    seen_files: HashSet<[u8; 32]>,
    /// Serialized `CaDirectory` blobs by digest.
    directories: Vec<([u8; 32], Vec<u8>)>,
}

/// Builds the CAS tree for a NAR as `parse_nar_stream` reads it.
struct CasIngest<'a> {
    backend: &'a CastoreBackend,
    rows: IngestRows,
}

impl NarVisitor for CasIngest<'_> {
    type Node = CaNode;

    fn regular(
        &mut self,
        executable: bool,
        _len: u64,
        contents: &mut dyn std::io::Read,
    ) -> color_eyre::Result<CaNode> {
        // StreamCDC cuts at the same points as `FastCDC` over the whole
        // file, so chunks still dedupe against data ingested in memory.
        let mut file_hasher = blake3::Hasher::new();
        let mut chunks = Vec::new();
        let mut total_size = 0u64;
        for chunk in fastcdc::v2020::StreamCDC::new(contents, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX) {
            let chunk = chunk.map_err(|e| color_eyre::eyre::eyre!("reading NAR contents: {e}"))?;
            file_hasher.update(&chunk.data);
            let digest = self.backend.stage_chunk(&chunk.data, &mut self.rows)?;
            chunks.push((digest, chunk.length as u64));
            total_size += chunk.length as u64;
        }

        let file_digest = *file_hasher.finalize().as_bytes();
        if self.rows.seen_files.insert(file_digest) {
            self.rows.files.push((file_digest, chunks));
        }

        Ok(CaNode {
            node: Some(ekapkgs_protocol::ekapkgs::v1::ca_node::Node::File(
                CaFileNode {
                    digest: Some(B3Digest {
                        digest: file_digest.to_vec(),
                    }),
                    size: total_size,
                    executable,
                },
            )),
        })
    }

    fn symlink(&mut self, target: String) -> color_eyre::Result<CaNode> {
        Ok(CaNode {
            node: Some(ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Symlink(
                CaSymlinkNode { target },
            )),
        })
    }

    fn directory(&mut self, entries: Vec<(String, CaNode)>) -> color_eyre::Result<CaNode> {
        let dir_size = entries.len() as u64;
        let ca_dir = CaDirectory {
            entries: entries
                .into_iter()
                .map(|(name, node)| CaDirectoryEntry {
                    name,
                    node: Some(node),
                })
                .collect(),
        };
        let encoded = ca_dir.encode_to_vec();
        let digest = *blake3::hash(&encoded).as_bytes();
        self.rows.directories.push((digest, encoded));
        Ok(CaNode {
            node: Some(ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Directory(
                CaDirectoryNode {
                    digest: Some(B3Digest {
                        digest: digest.to_vec(),
                    }),
                    size: dir_size,
                },
            )),
        })
    }
}

/// Whether two (hash, size) pairs describe the same NAR. Hashes may be in any
/// encoding nix uses; unparseable hashes never match.
fn same_nar(a_hash: &str, a_size: u64, b_hash: &str, b_size: u64) -> bool {
    match (
        ekapkgs_nix::hash::parse(a_hash),
        ekapkgs_nix::hash::parse(b_hash),
    ) {
        (Some(a), Some(b)) => a == b && a_size == b_size,
        _ => false,
    }
}

/// A reader that computes the sha256 and length of everything read through
/// it, for the placeholder narinfo of a NAR uploaded without one.
struct HashingReader<'a> {
    inner: &'a mut dyn std::io::Read,
    hasher: sha2::Sha256,
    len: u64,
}

impl<'a> HashingReader<'a> {
    fn new(inner: &'a mut dyn std::io::Read) -> Self {
        use sha2::Digest;
        Self {
            inner,
            hasher: sha2::Sha256::new(),
            len: 0,
        }
    }

    /// The hex sha256 and the length.
    fn finish(self) -> (String, u64) {
        use sha2::Digest;
        let digest = self.hasher.finalize();
        (
            digest.iter().map(|b| format!("{b:02x}")).collect(),
            self.len,
        )
    }
}

impl std::io::Read for HashingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
}

// --- Database helpers ---

/// Open a read-only database connection for the reader pool.
///
/// Skips the integrity check (already done by the write connection at startup)
/// and uses lighter pragmas since readers don't write.
fn open_db_reader(path: &Path) -> color_eyre::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;PRAGMA busy_timeout=5000;PRAGMA query_only=ON;PRAGMA \
         cache_size=-16384;PRAGMA mmap_size=1073741824;PRAGMA synchronous=NORMAL",
    )?;
    Ok(conn)
}

/// How long the shutdown checkpoint waits for readers to leave the WAL.
/// Kept well under systemd's stop timeout.
const SHUTDOWN_CHECKPOINT_BUSY_MS: u32 = 10_000;

/// Outcome of a TRUNCATE checkpoint: SQLite's busy flag (0 = WAL reset) and
/// the WAL size before and after.
struct WalCheckpoint {
    result: rusqlite::Result<i64>,
    before: u64,
    after: u64,
}

/// Path of the WAL file for a database.
fn wal_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.as_os_str().to_owned();
    p.push("-wal");
    PathBuf::from(p)
}

/// Fold a WAL left behind by the previous instance back into the database.
///
/// At startup this process is the only one with the database open and no
/// readers exist yet, so a TRUNCATE checkpoint always succeeds here. Once the
/// server is running, readers can block the reset indefinitely. A WAL left
/// behind usually means the previous instance crashed or was killed before
/// its shutdown checkpoint.
fn checkpoint_leftover_wal(conn: &Connection, db_path: &Path) {
    let wal = wal_path(db_path);
    let before = file_len(&wal);
    if before == 0 {
        return;
    }
    tracing::info!("checkpointing {before}-byte WAL left by the previous instance");
    let t = Instant::now();
    match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    }) {
        Ok(0) => tracing::info!(
            "startup WAL checkpoint: {before} -> {} bytes in {:?}",
            file_len(&wal),
            t.elapsed()
        ),
        Ok(_) => tracing::warn!(
            "startup WAL checkpoint was blocked — is another process using {}?",
            db_path.display()
        ),
        Err(e) => tracing::warn!("startup WAL checkpoint failed: {e}"),
    }
}

/// Size of a file in bytes, or 0 if it doesn't exist.
fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// Result of opening a database: the live connection plus an optional path to
/// a database whose rows still need copying into it.
struct OpenDbResult {
    conn: Connection,
    /// When set, background recovery copies rows from this database (corrupt,
    /// or an older schema) into the live one.
    recover_from: Option<PathBuf>,
    /// When `true`, the `path_files` table needs to be backfilled in the
    /// background.
    needs_backfill: bool,
    /// When `true`, the previous instance did not shut down cleanly and the
    /// background integrity check should run.
    needs_integrity_check: bool,
}

/// Exit status used when the background integrity check finds corruption.
const EXIT_DB_CORRUPT: i32 = 75;

/// Standard PRAGMAs applied to every writable connection.
///
/// `journal_size_limit` shrinks the WAL back to 64 MiB whenever it is reset,
/// so one burst of writes doesn't leave a multi-GB WAL behind.
const WRITER_PRAGMAS: &str = "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA \
                              foreign_keys=ON;PRAGMA busy_timeout=5000;PRAGMA \
                              cache_size=-65536;PRAGMA mmap_size=1073741824;PRAGMA \
                              journal_size_limit=67108864";

/// Page cache limit set by `WRITER_PRAGMAS` (`cache_size=-65536`).
const WRITER_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Page cache limit set by `open_db_reader` (`cache_size=-16384`).
///
/// Kept small: every reader caches pages separately, so the same hot pages
/// were held up to 16 times, while the kernel's page cache already keeps one
/// shared, reclaimable copy that a cache miss reads from.
const READER_CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// The page cache limit of `conn` in bytes, from `PRAGMA cache_size`
/// (negative values are KiB, positive values are pages).
fn page_cache_limit(conn: &Connection) -> Option<u64> {
    let size: i64 = conn
        .query_row("PRAGMA cache_size", [], |row| row.get(0))
        .ok()?;
    if size < 0 {
        return Some(size.unsigned_abs() * 1024);
    }
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .ok()?;
    Some(size.unsigned_abs() * page_size.unsigned_abs())
}

/// Marker file written by the background integrity check when it finds
/// corruption. Its presence makes the next startup move the database aside.
fn recovery_marker_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.as_os_str().to_owned();
    p.push(".needs-recovery");
    PathBuf::from(p)
}

/// Marker file naming a database that background recovery is copying rows
/// from. It survives restarts, so an interrupted copy resumes on the next
/// start, and is removed once the copy finishes.
fn recover_from_marker_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.as_os_str().to_owned();
    p.push(".recover-from");
    PathBuf::from(p)
}

/// Read the pending recovery source, if any. A marker pointing at a file
/// that no longer exists is removed.
fn pending_recovery_source(db_path: &Path) -> Option<PathBuf> {
    let marker = recover_from_marker_path(db_path);
    let source = PathBuf::from(std::fs::read_to_string(&marker).ok()?.trim());
    if source.exists() {
        tracing::info!("resuming recovery from {}", source.display());
        Some(source)
    } else {
        tracing::warn!(
            "recovery source {} no longer exists — skipping recovery",
            source.display()
        );
        let _ = std::fs::remove_file(&marker);
        None
    }
}

/// Move the database aside (tagging it with `label`), create a fresh one in
/// its place, and record the old file as the recovery source.
fn replace_with_fresh_db(path: &Path, label: &str) -> color_eyre::Result<OpenDbResult> {
    let source = move_db_aside(path, label)?;
    let conn = Connection::open(path)?;
    conn.execute_batch(WRITER_PRAGMAS)?;
    create_tables(&conn)?;
    mark_dirty(&conn);
    if let Some(source) = &source {
        std::fs::write(
            recover_from_marker_path(path),
            source.as_os_str().as_encoded_bytes(),
        )?;
        tracing::info!(
            "Created a fresh database at {}; rows from {} will be copied in the background",
            path.display(),
            source.display()
        );
    } else {
        tracing::info!("Created a fresh database at {}", path.display());
    }
    Ok(OpenDbResult {
        conn,
        recover_from: source,
        needs_backfill: false,
        // Freshly created, nothing to check.
        needs_integrity_check: false,
    })
}

/// Schema version of an open database: 0 when it has no tables yet, 1 for
/// databases created before versioning, otherwise `_meta.schema_version`.
fn stored_schema_version(conn: &Connection) -> i64 {
    let has_chunks: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'chunks')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_chunks {
        return 0;
    }
    conn.query_row(
        "SELECT value FROM _meta WHERE key = 'schema_version'",
        [],
        |row| row.get(0),
    )
    .unwrap_or(1)
}

/// Open the database without scanning it, so startup stays fast.
///
/// A clean-shutdown sentinel in `_meta` records whether the previous instance
/// exited normally. If it did not, `needs_integrity_check` is set and the
/// caller runs `PRAGMA quick_check` in the background
/// (`CastoreBackend::spawn_integrity_check`).
///
/// Two cases replace the database with a fresh one and copy the old rows
/// back in the background: a previous check found corruption (recovery
/// marker present), or the database uses an older schema.
fn open_db(path: &Path) -> color_eyre::Result<OpenDbResult> {
    log_db_file_sizes(path);

    let marker = recovery_marker_path(path);
    if marker.exists() {
        tracing::warn!(
            "recovery marker {} found — moving corrupt database aside",
            marker.display()
        );
        let result = replace_with_fresh_db(path, "corrupt")?;
        std::fs::remove_file(&marker)?;
        return Ok(result);
    }

    // SQLite reads all of a WAL left by the previous instance while opening.
    let t = Instant::now();
    let conn = Connection::open(path)?;
    conn.execute_batch(WRITER_PRAGMAS)?;
    tracing::info!("Opened database in {:?}", t.elapsed());
    checkpoint_leftover_wal(&conn, path);

    let version = stored_schema_version(&conn);
    tracing::info!("Database schema version {version} (current {SCHEMA_VERSION})");
    if version > SCHEMA_VERSION {
        return Err(color_eyre::eyre::eyre!(
            "{} has schema version {version}, but this ekapkgs-serve only supports up to \
             {SCHEMA_VERSION}",
            path.display()
        ));
    }
    if version == 1 {
        tracing::warn!(
            "{} uses schema v1 — copying it into a v{SCHEMA_VERSION} database in the background",
            path.display()
        );
        // Bring the old file up to the last v1 layout so the copy can read it,
        // and fold its WAL into the main file before moving it.
        let t = Instant::now();
        migrate_v1_columns(&conn)?;
        tracing::info!("v1 migration: updated columns in {:?}", t.elapsed());
        let t = Instant::now();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        tracing::info!(
            "v1 migration: checkpointed WAL into the old database in {:?}",
            t.elapsed()
        );
        drop(conn);
        return replace_with_fresh_db(path, "v1");
    }

    let t = Instant::now();
    create_tables(&conn)?;
    tracing::debug!("Ensured tables exist in {:?}", t.elapsed());

    // Recovery drops the GC indexes while it copies and rebuilds them at the
    // end; building them here on a large table would stall startup.
    let recover_from = pending_recovery_source(path);
    if recover_from.is_none() {
        let missing = if db_is_empty(&conn) {
            Vec::new()
        } else {
            missing_gc_indexes(&conn)
        };
        if !missing.is_empty() {
            tracing::info!(
                "Building missing GC indexes ({}) — this reads the whole table",
                missing.join(", ")
            );
        }
        let t = Instant::now();
        conn.execute_batch(GC_INDEXES)?;
        if !missing.is_empty() {
            tracing::info!("Built GC indexes in {:?}", t.elapsed());
        }
    }

    // A brand-new database has no rows to verify. Otherwise, a missing or
    // zero sentinel means the previous instance crashed.
    let clean: bool = conn
        .query_row(
            "SELECT value FROM _meta WHERE key = 'clean_shutdown'",
            [],
            |row| row.get::<_, i64>(0).map(|v| v == 1),
        )
        .unwrap_or_else(|_| db_is_empty(&conn));

    if clean {
        tracing::info!("clean shutdown detected — skipping integrity check");
    } else {
        tracing::info!("no clean-shutdown sentinel — integrity check will run in the background");
    }

    // Clear the sentinel so a crash before the next clean shutdown is
    // detected on the following startup.
    mark_dirty(&conn);

    let needs_backfill = recover_from.is_none() && path_files_needs_backfill(&conn);
    if needs_backfill {
        tracing::info!("path_files is empty — it will be backfilled in the background");
    }

    Ok(OpenDbResult {
        conn,
        recover_from,
        needs_backfill,
        needs_integrity_check: !clean,
    })
}

/// `true` when the database has no stored paths or chunks.
fn db_is_empty(conn: &Connection) -> bool {
    let has_rows: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM cas_paths) OR EXISTS(SELECT 1 FROM chunks)",
            [],
            |row| row.get(0),
        )
        .unwrap_or(true);
    !has_rows
}

/// Rename the database and its WAL/SHM sidecars to `*.<label>-<ts>`.
/// Returns the new path of the main database file, if it existed.
fn move_db_aside(path: &Path, label: &str) -> color_eyre::Result<Option<PathBuf>> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let path_str = path.as_os_str().to_string_lossy();
    let mut corrupt_main = None;
    for suffix in &["", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{path_str}{suffix}"));
        if src.exists() {
            let dst = PathBuf::from(format!("{path_str}{suffix}.{label}-{ts}"));
            tracing::warn!("renaming {} -> {}", src.display(), dst.display());
            std::fs::rename(&src, &dst)?;
            if suffix.is_empty() {
                corrupt_main = Some(dst);
            }
        }
    }
    Ok(corrupt_main)
}

enum IntegrityResult {
    Ok,
    Corrupt(String),
    Error(color_eyre::Report),
}

/// Run `PRAGMA quick_check` on a separate read-only connection.
///
/// Readers don't block the writer in WAL mode, so the server keeps serving
/// while this runs.
///
/// While the check runs, its interrupt handle is stored in `interrupt` (when
/// given) so shutdown can cancel it. A cancelled check reports `Error`, which
/// leaves the database marked unclean so the check runs again next start.
fn run_quick_check(
    path: &Path,
    interrupt: Option<&Mutex<Option<rusqlite::InterruptHandle>>>,
) -> IntegrityResult {
    let conn = match open_db_reader(path) {
        Ok(c) => c,
        Err(e) => {
            return match e.downcast::<rusqlite::Error>() {
                Ok(e) => classify_sqlite_error(e),
                Err(e) => IntegrityResult::Error(e),
            };
        },
    };
    if let Some(slot) = interrupt {
        *slot.lock().expect("integrity interrupt lock") = Some(conn.get_interrupt_handle());
    }
    // quick_check returns one row per problem (up to 100), or a single "ok".
    let rows: rusqlite::Result<Vec<String>> = conn
        .prepare("PRAGMA quick_check")
        .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect());
    let result = match rows {
        Ok(rows) if rows.len() == 1 && rows[0] == "ok" => IntegrityResult::Ok,
        Ok(rows) => IntegrityResult::Corrupt(rows.join("; ")),
        Err(e) => classify_sqlite_error(e),
    };
    if let Some(slot) = interrupt {
        *slot.lock().expect("integrity interrupt lock") = None;
    }
    result
}

/// SQLite reports some corruption as an error rather than a check row.
fn classify_sqlite_error(e: rusqlite::Error) -> IntegrityResult {
    match e {
        rusqlite::Error::SqliteFailure(err, msg)
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            IntegrityResult::Corrupt(msg.unwrap_or_else(|| err.to_string()))
        },
        e => IntegrityResult::Error(e.into()),
    }
}

/// Set the clean-shutdown sentinel so the next startup skips the integrity
/// check. Called from `CastoreBackend::mark_clean_shutdown`.
fn mark_clean(conn: &Connection) {
    let _ = conn.execute(
        "INSERT OR REPLACE INTO _meta (key, value) VALUES ('clean_shutdown', 1)",
        [],
    );
}

/// Clear the clean-shutdown sentinel. Called at startup so a crash before the
/// next `mark_clean` is detected.
fn mark_dirty(conn: &Connection) {
    let _ = conn.execute(
        "INSERT OR REPLACE INTO _meta (key, value) VALUES ('clean_shutdown', 0)",
        [],
    );
}

/// Logs how far the copy of one table has got, at most every
/// `PROGRESS_INTERVAL`.
struct TableProgress {
    table: &'static str,
    started: Instant,
    last_log: Instant,
}

impl TableProgress {
    fn start(table: &'static str) -> Self {
        tracing::info!("recovery: copying {table}");
        let now = Instant::now();
        Self {
            table,
            started: now,
            last_log: now,
        }
    }

    /// Called after each committed batch with the running totals.
    fn batch(&mut self, rows: u64, errors: u64) {
        if self.last_log.elapsed() < PROGRESS_INTERVAL {
            return;
        }
        let secs = self.started.elapsed().as_secs_f64().max(1.0);
        tracing::info!(
            "recovery: {}: {rows} rows copied so far ({:.0} rows/s, {errors} errors)",
            self.table,
            rows as f64 / secs,
        );
        self.last_log = Instant::now();
    }

    fn finish(self, rows: u64) {
        tracing::info!(
            "recovery: copied {rows} {} rows in {:?}",
            self.table,
            self.started.elapsed()
        );
    }
}

struct RecoveryStats {
    paths: u64,
    chunks: u64,
    file_chunks: u64,
    directories: u64,
    errors: u64,
}

/// Secondary indexes that only GC reads. Recovery drops them while bulk
/// loading (maintaining them per row is most of the insert cost) and builds
/// them once at the end; GC is held off until then via `path_files_ready`.
const GC_INDEXES: &str = "CREATE INDEX IF NOT EXISTS idx_path_files_file_digest ON \
                          path_files(file_digest);
     CREATE INDEX IF NOT EXISTS idx_file_chunks_digest ON file_chunks(chunk_digest);
     CREATE INDEX IF NOT EXISTS idx_cas_paths_last_access ON cas_paths(last_access);";

/// Names of the `GC_INDEXES` that don't exist yet.
fn missing_gc_indexes(conn: &Connection) -> Vec<&'static str> {
    [
        "idx_path_files_file_digest",
        "idx_file_chunks_digest",
        "idx_cas_paths_last_access",
    ]
    .into_iter()
    .filter(|name| {
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                params![name],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(true)
    })
    .collect()
}

/// Log the sizes of the database and its WAL before opening them. A large WAL
/// left by an unclean shutdown is read on open and then checkpointed.
fn log_db_file_sizes(path: &Path) {
    let size = |p: &Path| std::fs::metadata(p).ok().map(|m| m.len());
    let wal = wal_path(path);
    let fb = ekapkgs_ui::format::format_bytes;
    match size(path) {
        Some(db) => tracing::info!(
            "Opening database at {} ({}, WAL {})",
            path.display(),
            fb(db),
            size(&wal).map_or_else(|| "absent".to_owned(), fb)
        ),
        None => tracing::info!("Opening database at {} (new)", path.display()),
    }
    if size(&wal).is_some_and(|w| w > 256 * 1024 * 1024) {
        tracing::warn!(
            "WAL is large; SQLite reads all of it while opening, which can take minutes on slow \
             disks"
        );
    }
}

/// Best-effort recovery: open the source DB (corrupt, or an older schema)
/// read-only, iterate each table, and copy readable rows into the live
/// database. Rows on corrupt pages fail to read and are skipped. Inserts are
/// `OR IGNORE`, so a run interrupted by a restart can simply start over.
///
/// For the duration of the copy the writer connection gets a larger page
/// cache and `synchronous=NORMAL` (still crash-safe in WAL mode; the source
/// file is kept, so a power loss only means re-running recovery), and the
/// GC-only indexes are dropped. All of this is undone afterwards, even if the
/// copy fails.
fn recover_from_corrupt(
    backend: &CastoreBackend,
    source: &Path,
) -> color_eyre::Result<RecoveryStats> {
    tracing::info!(
        "recovery: dropping GC indexes and raising the writer page cache to 512 MiB until the \
         copy finishes"
    );
    {
        let db = backend.db.lock().expect("db lock");
        db.execute_batch(
            "PRAGMA cache_size=-524288;
             PRAGMA synchronous=NORMAL;
             DROP INDEX IF EXISTS idx_path_files_file_digest;
             DROP INDEX IF EXISTS idx_file_chunks_digest;
             DROP INDEX IF EXISTS idx_cas_paths_last_access;",
        )?;
    }

    let result = copy_rows_from_corrupt(backend, source);

    let t = Instant::now();
    let db = backend.db.lock().expect("db lock");
    // A failed batch can leave its transaction open.
    if !db.is_autocommit() {
        let _ = db.execute_batch("ROLLBACK");
    }
    tracing::info!("recovery: rebuilding GC indexes");
    db.execute_batch(GC_INDEXES)?;
    db.execute_batch(WRITER_PRAGMAS)?;
    tracing::info!("recovery: rebuilt GC indexes in {:?}", t.elapsed());
    result
}

fn copy_rows_from_corrupt(
    backend: &CastoreBackend,
    source: &Path,
) -> color_eyre::Result<RecoveryStats> {
    let src = Connection::open_with_flags(
        source,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // No integrity check: a corrupt source is expected, and unreadable rows
    // are skipped below.
    // Use a large busy timeout in case WAL recovery is in progress.
    src.execute_batch("PRAGMA busy_timeout=10000;")?;

    let mut stats = RecoveryStats {
        paths: 0,
        chunks: 0,
        file_chunks: 0,
        directories: 0,
        errors: 0,
    };

    // Rows are read from the corrupt DB without holding the write lock,
    // buffered into batches, then flushed to the live DB in short
    // transactions. This keeps the write lock free for incoming requests.
    const BATCH_SIZE: usize = 5_000;
    // If we hit this many consecutive read errors the B-tree is probably
    // destroyed and continued iteration is pointless.
    const MAX_CONSECUTIVE_ERRORS: u32 = 100;

    // --- Recover chunks table ---
    // This must come first since cas_paths and file_chunks reference chunks.
    //
    // A v1 source keeps small chunk data in a `data` column; that data is
    // appended to packs here. A v2 source already points into the packs,
    // which are shared, so its pack locations are copied as-is.
    struct ChunkRow {
        digest: Vec<u8>,
        size: i64,
        ref_count: i64,
        zstd_level: Option<i32>,
        disk_size: i64,
        data: Option<Vec<u8>>,
        pack_id: Option<u32>,
        pack_offset: Option<i64>,
    }

    let chunk_query = if src.prepare("SELECT data FROM chunks LIMIT 0").is_ok() {
        "SELECT digest, size, ref_count, zstd_level, disk_size, data, NULL, NULL FROM chunks"
    } else {
        "SELECT digest, size, ref_count, zstd_level, disk_size, NULL, pack_id, pack_offset FROM \
         chunks"
    };

    let mut progress = TableProgress::start("chunks");
    if let Ok(mut stmt) = src.prepare(chunk_query) {
        if let Ok(mut rows) = stmt.query([]) {
            let mut buf: Vec<ChunkRow> = Vec::with_capacity(BATCH_SIZE);
            let mut consecutive_errs = 0u32;
            let mut done = false;
            while !done {
                // Read phase: no write lock held.
                buf.clear();
                while buf.len() < BATCH_SIZE {
                    match rows.next() {
                        Ok(Some(row)) => {
                            consecutive_errs = 0;
                            let digest: Vec<u8> = match row.get(0) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip chunk row: {e}");
                                    continue;
                                },
                            };
                            buf.push(ChunkRow {
                                digest,
                                size: row.get(1).unwrap_or(0),
                                ref_count: row.get(2).unwrap_or(1),
                                zstd_level: row.get(3).unwrap_or(None),
                                disk_size: row.get(4).unwrap_or(0),
                                data: row.get(5).unwrap_or(None),
                                pack_id: row.get(6).unwrap_or(None),
                                pack_offset: row.get(7).unwrap_or(None),
                            });
                        },
                        Ok(None) => {
                            done = true;
                            break;
                        },
                        Err(e) => {
                            stats.errors += 1;
                            consecutive_errs += 1;
                            tracing::debug!("skipping corrupt chunks row: {e}");
                            if consecutive_errs >= MAX_CONSECUTIVE_ERRORS {
                                tracing::warn!(
                                    "too many consecutive errors in chunks table, stopping"
                                );
                                done = true;
                                break;
                            }
                        },
                    }
                }
                // Write phase: short lock hold.
                if !buf.is_empty() {
                    let db = backend.db.lock().expect("db lock");
                    db.execute_batch("BEGIN")?;
                    let mut ins = db.prepare_cached(
                        "INSERT OR IGNORE INTO chunks (digest, size, ref_count, zstd_level, \
                         disk_size, pack_id, pack_offset) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )?;
                    for row in &buf {
                        let mut pack_id = row.pack_id;
                        let mut pack_offset = row.pack_offset;
                        let mut disk_size = row.disk_size;
                        if let Some(data) = &row.data {
                            let Ok(digest) = <[u8; 32]>::try_from(row.digest.as_slice()) else {
                                stats.errors += 1;
                                continue;
                            };
                            // Already copied (resumed run): appending again
                            // would only leave a dead pack record.
                            if chunk_row_exists(&db, &digest)? {
                                stats.chunks += 1;
                                continue;
                            }
                            if blake3::hash(data).as_bytes() != &digest {
                                tracing::debug!(
                                    "skip chunk {}: data mismatch",
                                    hex_encode(&digest)
                                );
                                stats.errors += 1;
                                continue;
                            }
                            let (id, offset) = backend.packs.append(&digest, data)?;
                            pack_id = Some(id);
                            pack_offset = Some(offset as i64);
                            disk_size = (pack::RECORD_OVERHEAD + data.len() as u64) as i64;
                        }
                        if ins
                            .execute(params![
                                row.digest,
                                row.size,
                                row.ref_count,
                                row.zstd_level,
                                disk_size,
                                pack_id,
                                pack_offset,
                            ])
                            .is_ok()
                        {
                            stats.chunks += 1;
                        } else {
                            stats.errors += 1;
                        }
                    }
                    drop(ins);
                    // Pack data must be durable before the rows that point at it.
                    backend.packs.sync()?;
                    db.execute_batch("COMMIT")?;
                    progress.batch(stats.chunks, stats.errors);
                }
            }
        }
    }
    progress.finish(stats.chunks);

    // --- Recover file_chunks table ---
    type FileChunkRow = (Vec<u8>, i64, Vec<u8>, i64);

    let mut progress = TableProgress::start("file_chunks");
    if let Ok(mut stmt) =
        src.prepare("SELECT file_digest, chunk_index, chunk_digest, chunk_size FROM file_chunks")
    {
        if let Ok(mut rows) = stmt.query([]) {
            let mut buf: Vec<FileChunkRow> = Vec::with_capacity(BATCH_SIZE);
            let mut consecutive_errs = 0u32;
            let mut done = false;
            while !done {
                buf.clear();
                while buf.len() < BATCH_SIZE {
                    match rows.next() {
                        Ok(Some(row)) => {
                            consecutive_errs = 0;
                            let file_digest: Vec<u8> = match row.get(0) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip file_chunks row: {e}");
                                    continue;
                                },
                            };
                            let chunk_index: i64 = row.get(1).unwrap_or(0);
                            let chunk_digest: Vec<u8> = match row.get(2) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip file_chunks row: {e}");
                                    continue;
                                },
                            };
                            let chunk_size: i64 = row.get(3).unwrap_or(0);
                            buf.push((file_digest, chunk_index, chunk_digest, chunk_size));
                        },
                        Ok(None) => {
                            done = true;
                            break;
                        },
                        Err(e) => {
                            stats.errors += 1;
                            consecutive_errs += 1;
                            tracing::debug!("skipping corrupt file_chunks row: {e}");
                            if consecutive_errs >= MAX_CONSECUTIVE_ERRORS {
                                tracing::warn!(
                                    "too many consecutive errors in file_chunks table, stopping"
                                );
                                done = true;
                                break;
                            }
                        },
                    }
                }
                if !buf.is_empty() {
                    let db = backend.db.lock().expect("db lock");
                    db.execute_batch("BEGIN")?;
                    let mut ins = db.prepare_cached(
                        "INSERT OR IGNORE INTO file_chunks (file_digest, chunk_index, \
                         chunk_digest, chunk_size) VALUES (?1, ?2, ?3, ?4)",
                    )?;
                    for (file_digest, chunk_index, chunk_digest, chunk_size) in &buf {
                        if ins
                            .execute(params![file_digest, chunk_index, chunk_digest, chunk_size])
                            .is_ok()
                        {
                            stats.file_chunks += 1;
                        } else {
                            stats.errors += 1;
                        }
                    }
                    db.execute_batch("COMMIT")?;
                    progress.batch(stats.file_chunks, stats.errors);
                }
            }
        }
    }
    progress.finish(stats.file_chunks);

    // --- Recover directories table ---
    type DirRow = (Vec<u8>, Vec<u8>);

    let mut progress = TableProgress::start("directories");
    if let Ok(mut stmt) = src.prepare("SELECT digest, data FROM directories") {
        if let Ok(mut rows) = stmt.query([]) {
            let mut buf: Vec<DirRow> = Vec::with_capacity(BATCH_SIZE);
            let mut consecutive_errs = 0u32;
            let mut done = false;
            while !done {
                buf.clear();
                while buf.len() < BATCH_SIZE {
                    match rows.next() {
                        Ok(Some(row)) => {
                            consecutive_errs = 0;
                            let digest: Vec<u8> = match row.get(0) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip directories row: {e}");
                                    continue;
                                },
                            };
                            let data: Vec<u8> = match row.get(1) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip directories row: {e}");
                                    continue;
                                },
                            };
                            buf.push((digest, data));
                        },
                        Ok(None) => {
                            done = true;
                            break;
                        },
                        Err(e) => {
                            stats.errors += 1;
                            consecutive_errs += 1;
                            tracing::debug!("skipping corrupt directories row: {e}");
                            if consecutive_errs >= MAX_CONSECUTIVE_ERRORS {
                                tracing::warn!(
                                    "too many consecutive errors in directories table, stopping"
                                );
                                done = true;
                                break;
                            }
                        },
                    }
                }
                if !buf.is_empty() {
                    let db = backend.db.lock().expect("db lock");
                    db.execute_batch("BEGIN")?;
                    let mut ins = db.prepare_cached(
                        "INSERT OR IGNORE INTO directories (digest, data) VALUES (?1, ?2)",
                    )?;
                    for (digest, data) in &buf {
                        if ins.execute(params![digest, data]).is_ok() {
                            stats.directories += 1;
                        } else {
                            stats.errors += 1;
                        }
                    }
                    db.execute_batch("COMMIT")?;
                    progress.batch(stats.directories, stats.errors);
                }
            }
        }
    }
    progress.finish(stats.directories);

    // --- Recover cas_paths table ---
    #[allow(clippy::type_complexity)]
    type CasPathRow = (
        String,
        String,
        String,
        i64,
        Vec<u8>,
        String,
        String,
        String,
        String,
        i64,
        i64,
    );

    let mut progress = TableProgress::start("cas_paths");
    if let Ok(mut stmt) = src.prepare(
        "SELECT hash, store_path, nar_hash, nar_size, root_node, references_, signatures, ca, \
         deriver, added_at, last_access FROM cas_paths",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            let mut buf: Vec<CasPathRow> = Vec::with_capacity(BATCH_SIZE);
            let mut consecutive_errs = 0u32;
            let mut done = false;
            while !done {
                buf.clear();
                while buf.len() < BATCH_SIZE {
                    match rows.next() {
                        Ok(Some(row)) => {
                            consecutive_errs = 0;
                            let hash: String = match row.get(0) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip cas_paths row: {e}");
                                    continue;
                                },
                            };
                            let store_path: String = row.get(1).unwrap_or_default();
                            let nar_hash: String = row.get(2).unwrap_or_default();
                            let nar_size: i64 = row.get(3).unwrap_or(0);
                            let root_node: Vec<u8> = match row.get(4) {
                                Ok(v) => v,
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip cas_paths row (no root_node): {e}");
                                    continue;
                                },
                            };
                            let references: String = row.get(5).unwrap_or_default();
                            let signatures: String = row.get(6).unwrap_or_default();
                            let ca: String = row.get(7).unwrap_or_default();
                            let deriver: String = row.get(8).unwrap_or_default();
                            let added_at: i64 = row.get(9).unwrap_or(0);
                            let last_access: i64 = row.get(10).unwrap_or(0);
                            buf.push((
                                hash,
                                store_path,
                                nar_hash,
                                nar_size,
                                root_node,
                                references,
                                signatures,
                                ca,
                                deriver,
                                added_at,
                                last_access,
                            ));
                        },
                        Ok(None) => {
                            done = true;
                            break;
                        },
                        Err(e) => {
                            stats.errors += 1;
                            consecutive_errs += 1;
                            tracing::debug!("skipping corrupt cas_paths row: {e}");
                            if consecutive_errs >= MAX_CONSECUTIVE_ERRORS {
                                tracing::warn!(
                                    "too many consecutive errors in cas_paths table, stopping"
                                );
                                done = true;
                                break;
                            }
                        },
                    }
                }
                if !buf.is_empty() {
                    let db = backend.db.lock().expect("db lock");
                    db.execute_batch("BEGIN")?;
                    let mut ins = db.prepare_cached(
                        "INSERT OR IGNORE INTO cas_paths (hash, store_path, nar_hash, nar_size, \
                         root_node, references_, signatures, ca, deriver, added_at, last_access) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    )?;
                    let mut ins_pf = db.prepare_cached(
                        "INSERT OR IGNORE INTO path_files (path_hash, file_digest) VALUES (?1, ?2)",
                    )?;
                    for (
                        hash,
                        store_path,
                        nar_hash,
                        nar_size,
                        root_node,
                        references,
                        signatures,
                        ca,
                        deriver,
                        added_at,
                        last_access,
                    ) in &buf
                    {
                        if ins
                            .execute(params![
                                hash,
                                store_path,
                                nar_hash,
                                nar_size,
                                root_node,
                                references,
                                signatures,
                                ca,
                                deriver,
                                added_at,
                                last_access
                            ])
                            .is_ok()
                        {
                            stats.paths += 1;
                            // Populate path_files for GC reference tracking.
                            if let Ok(root_ca) = CaNode::decode(root_node.as_slice()) {
                                let mut fds = HashSet::new();
                                CastoreBackend::collect_file_digests_from_tree(
                                    &db, &root_ca, &mut fds,
                                );
                                for fd in &fds {
                                    let _ = ins_pf.execute(params![hash, fd.as_slice()]);
                                }
                            }
                        } else {
                            stats.errors += 1;
                        }
                    }
                    db.execute_batch("COMMIT")?;
                    progress.batch(stats.paths, stats.errors);
                }
            }
        }
    }
    progress.finish(stats.paths);

    Ok(stats)
}

/// Create the current-schema tables if they don't exist. Only called on new
/// or current-schema databases; v1 databases are copied, never upgraded in
/// place. The GC indexes are created separately (`GC_INDEXES`).
fn create_tables(conn: &Connection) -> color_eyre::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _meta (
            key   TEXT PRIMARY KEY,
            value INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS cas_paths (
            hash         TEXT PRIMARY KEY,
            store_path   TEXT NOT NULL,
            nar_hash     TEXT NOT NULL,
            nar_size     INTEGER NOT NULL,
            root_node    BLOB NOT NULL,
            references_  TEXT NOT NULL DEFAULT '',
            signatures   TEXT NOT NULL DEFAULT '',
            ca           TEXT NOT NULL DEFAULT '',
            deriver      TEXT NOT NULL DEFAULT '',
            added_at     INTEGER NOT NULL,
            last_access  INTEGER NOT NULL DEFAULT 0
        );
        -- Small chunks live in pack files (pack_id, pack_offset); larger ones
        -- in chunks/ (zstd-compressed when zstd_level IS NOT NULL).
        CREATE TABLE IF NOT EXISTS chunks (
            digest         BLOB PRIMARY KEY,
            size           INTEGER NOT NULL,
            ref_count      INTEGER NOT NULL DEFAULT 1,
            zstd_level     INTEGER DEFAULT NULL,
            disk_size      INTEGER NOT NULL DEFAULT 0,
            pack_id        INTEGER DEFAULT NULL,
            pack_offset    INTEGER DEFAULT NULL
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS file_chunks (
            file_digest  BLOB NOT NULL,
            chunk_index  INTEGER NOT NULL,
            chunk_digest BLOB NOT NULL,
            chunk_size   INTEGER NOT NULL,
            PRIMARY KEY (file_digest, chunk_index)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS directories (
            digest       BLOB PRIMARY KEY,
            data         BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS path_files (
            path_hash    TEXT NOT NULL,
            file_digest  BLOB NOT NULL,
            PRIMARY KEY (path_hash, file_digest)
        ) WITHOUT ROWID;",
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO _meta (key, value) VALUES ('schema_version', ?1)",
        params![SCHEMA_VERSION],
    )?;
    Ok(())
}

/// `true` if `conn` can see a chunk row for `digest` (including rows written
/// earlier in its own open transaction).
fn chunk_row_exists(conn: &Connection, digest: &[u8; 32]) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM chunks WHERE digest = ?1)")?
        .query_row(params![digest.as_slice()], |row| row.get(0))
}

/// Fail unless the database at `conn` uses the current schema. For offline
/// tools that must not touch an unmigrated database.
pub fn require_current_schema(conn: &Connection) -> color_eyre::Result<()> {
    match stored_schema_version(conn) {
        SCHEMA_VERSION => Ok(()),
        v => Err(color_eyre::eyre::eyre!(
            "database has schema version {v}, expected {SCHEMA_VERSION}; start ekapkgs-serve once \
             to migrate it"
        )),
    }
}

/// Returns `true` when the `path_files` table exists but is empty while
/// `cas_paths` has rows — i.e. a backfill is needed.
fn path_files_needs_backfill(conn: &Connection) -> bool {
    // EXISTS stops at the first row; COUNT(*) would scan the whole table on
    // the startup path.
    let exists = |table: &str| -> bool {
        conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table})"),
            [],
            |row| row.get(0),
        )
        .unwrap_or(false)
    };
    !exists("path_files") && exists("cas_paths")
}

/// Bring a v1 database to the last v1 column layout (`last_access`,
/// `zstd_level`, `disk_size`, `data`) so recovery can copy it with one query
/// per table.
fn migrate_v1_columns(conn: &Connection) -> color_eyre::Result<()> {
    let has_last_access: bool = conn
        .prepare("SELECT last_access FROM cas_paths LIMIT 0")
        .is_ok();
    if !has_last_access {
        conn.execute_batch(
            "ALTER TABLE cas_paths ADD COLUMN last_access INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    migrate_v1_compression_columns(conn)
}

/// Migrate v1 chunk compression columns to the `zstd_level` scheme.
///
/// - Already has `zstd_level`: nothing to do.
/// - Has `storage_format`: migrate to `zstd_level`.
/// - Has neither: add `zstd_level`, `disk_size`, `data`.
fn migrate_v1_compression_columns(conn: &Connection) -> color_eyre::Result<()> {
    let has_zstd_level: bool = conn
        .prepare("SELECT zstd_level FROM chunks LIMIT 0")
        .is_ok();
    if has_zstd_level {
        return Ok(());
    }

    let has_storage_format: bool = conn
        .prepare("SELECT storage_format FROM chunks LIMIT 0")
        .is_ok();

    if has_storage_format {
        // Migrate from storage_format to zstd_level.
        // storage_format=0 (Raw) -> NULL (incompressible)
        // storage_format=1 (Inline) -> NULL (inline, data IS NOT NULL)
        // storage_format=2 (Compressed) -> 1 (hot-path, eligible for background recompression)
        conn.execute_batch(
            "ALTER TABLE chunks ADD COLUMN zstd_level INTEGER DEFAULT NULL;
             UPDATE chunks SET zstd_level = 1 WHERE storage_format = 2;",
        )?;
    } else {
        // Very old DB: add all compression columns.
        conn.execute_batch(
            "ALTER TABLE chunks ADD COLUMN zstd_level INTEGER DEFAULT NULL;
             ALTER TABLE chunks ADD COLUMN disk_size INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE chunks ADD COLUMN data BLOB DEFAULT NULL;",
        )?;
    }
    Ok(())
}

/// Migrate on-disk `.dir` files into the SQLite `directories` table,
/// then remove the `dirs/` directory.
fn migrate_dirs_to_db(conn: &Connection, dirs_path: &Path) -> color_eyre::Result<()> {
    let entries: Vec<_> = std::fs::read_dir(dirs_path)?
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "dir"))
        .collect();

    if entries.is_empty() {
        let _ = std::fs::remove_dir(dirs_path);
        return Ok(());
    }

    tracing::info!(
        "Migrating {} directory files from disk to SQLite",
        entries.len()
    );

    let tx = conn.unchecked_transaction()?;
    for entry in &entries {
        let data = std::fs::read(entry.path())?;
        let digest = blake3::hash(&data);
        tx.execute(
            "INSERT OR IGNORE INTO directories (digest, data) VALUES (?1, ?2)",
            params![digest.as_bytes().as_slice(), data],
        )?;
    }
    tx.commit()?;

    // Remove migrated files and the directory.
    for entry in &entries {
        let _ = std::fs::remove_file(entry.path());
    }
    let _ = std::fs::remove_dir(dirs_path);

    Ok(())
}

// --- Utility functions ---

fn hex_encode(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use ekapkgs_nix::nar::write_nar;

    use super::*;

    fn setup_backend() -> (tempfile::TempDir, CastoreBackend) {
        let dir = tempfile::TempDir::new().unwrap();
        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        (dir, backend)
    }

    fn read_clean_flag(dir: &Path) -> Option<i64> {
        let conn = Connection::open(dir.join("castore.db")).unwrap();
        conn.query_row(
            "SELECT value FROM _meta WHERE key = 'clean_shutdown'",
            [],
            |row| row.get(0),
        )
        .ok()
    }

    fn insert_dummy_chunk(dir: &Path) {
        let conn = Connection::open(dir.join("castore.db")).unwrap();
        conn.execute(
            "INSERT INTO chunks (digest, size) VALUES (?1, 1)",
            params![vec![0u8; 32]],
        )
        .unwrap();
    }

    #[test]
    fn page_cache_limits_match_pragmas() {
        let (dir, _backend) = setup_backend();
        let db_path = dir.path().join("castore.db");
        let writer = Connection::open(&db_path).unwrap();
        writer.execute_batch(WRITER_PRAGMAS).unwrap();
        assert_eq!(page_cache_limit(&writer), Some(WRITER_CACHE_BYTES));
        let reader = open_db_reader(&db_path).unwrap();
        assert_eq!(page_cache_limit(&reader), Some(READER_CACHE_BYTES));
    }

    #[test]
    fn memory_components_report_caches_and_blooms() {
        let (_dir, backend) = setup_backend();
        let components = backend.memory_components();
        let get = |name: &str| {
            components
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("missing component {name}"))
        };
        let writer = get("SQLite writer page cache");
        assert!(writer.is_limit);
        assert_eq!(writer.bytes, WRITER_CACHE_BYTES);
        // No reader has been used yet, so none are open.
        assert_eq!(get("SQLite reader page caches").bytes, 0);
        assert!(get("chunk bloom filter").bytes > 0);
        assert_eq!(get("directory cache").entries, 0);
    }

    #[test]
    fn backfill_check_uses_row_existence() {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn).unwrap();
        assert!(!path_files_needs_backfill(&conn));
        conn.execute(
            "INSERT INTO cas_paths (hash, store_path, nar_hash, nar_size, root_node, added_at) \
             VALUES ('h', '/nix/store/h-x', 'sha256:x', 1, x'00', 0)",
            [],
        )
        .unwrap();
        assert!(path_files_needs_backfill(&conn));
        conn.execute(
            "INSERT INTO path_files (path_hash, file_digest) VALUES ('h', x'00')",
            [],
        )
        .unwrap();
        assert!(!path_files_needs_backfill(&conn));
    }

    #[test]
    fn fresh_db_needs_no_integrity_check() {
        let (dir, backend) = setup_backend();
        assert!(backend.integrity_verified());
        backend.mark_clean_shutdown();
        drop(backend);
        assert_eq!(read_clean_flag(dir.path()), Some(1));
    }

    /// Write enough rows through the backend's write connection to leave
    /// frames in the WAL.
    fn fill_wal(backend: &CastoreBackend) {
        let db = backend.db.lock().unwrap();
        for i in 0..64u8 {
            db.execute(
                "INSERT INTO chunks (digest, size) VALUES (?1, 1)",
                params![vec![i; 32]],
            )
            .unwrap();
        }
    }

    #[test]
    fn shutdown_truncates_wal_without_dropping_backend() {
        let (dir, backend) = setup_backend();
        fill_wal(&backend);
        // Open a pooled reader so shutdown has one to close.
        let _ = backend.total_paths().unwrap();
        let wal = wal_path(&dir.path().join("castore.db"));
        assert!(file_len(&wal) > 0);

        backend.shutdown();

        assert_eq!(file_len(&wal), 0);
        assert!(backend.is_shutting_down());
        assert_eq!(read_clean_flag(dir.path()), Some(1));
        // The real process exits without dropping the backend; mirror that.
        std::mem::forget(backend);
    }

    #[test]
    fn leftover_wal_is_checkpointed_at_startup() {
        let (dir, backend) = setup_backend();
        fill_wal(&backend);
        // Leak instead of drop, so SQLite never gets its close-time
        // checkpoint and the WAL is left behind, as after a crash.
        std::mem::forget(backend);
        let wal = wal_path(&dir.path().join("castore.db"));
        let before = file_len(&wal);
        assert!(before > 0);

        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        // Startup writes the dirty sentinel after the checkpoint, so a frame
        // or two remain; the previous instance's frames are gone.
        let after = file_len(&wal);
        assert!(after < before / 4, "WAL {before} -> {after} bytes");
        let chunks: i64 = backend
            .acquire_reader()
            .query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(chunks, 64);
    }

    #[test]
    fn backfill_needed_only_when_path_files_empty_and_paths_exist() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE path_files (x); CREATE TABLE cas_paths (x);")
            .unwrap();
        assert!(!path_files_needs_backfill(&conn));
        conn.execute("INSERT INTO cas_paths VALUES (1)", [])
            .unwrap();
        assert!(path_files_needs_backfill(&conn));
        conn.execute("INSERT INTO path_files VALUES (1)", [])
            .unwrap();
        assert!(!path_files_needs_backfill(&conn));
    }

    #[test]
    fn unclean_shutdown_defers_integrity_check() {
        let (dir, backend) = setup_backend();
        drop(backend); // no mark_clean_shutdown: simulates a crash
        insert_dummy_chunk(dir.path());

        let backend = Arc::new(
            CastoreBackend::new(
                dir.path().to_path_buf(),
                ChunkCompressionConfig::default(),
                false,
            )
            .unwrap(),
        );
        // Startup returned without running the check.
        assert!(!backend.integrity_verified());

        // Shutting down before the check finishes keeps the flag dirty.
        backend.mark_clean_shutdown();
        assert_eq!(read_clean_flag(dir.path()), Some(0));

        backend.spawn_integrity_check();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !backend.integrity_verified() {
            assert!(Instant::now() < deadline, "integrity check did not finish");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        backend.mark_clean_shutdown();
        assert_eq!(read_clean_flag(dir.path()), Some(1));
    }

    #[test]
    fn recovery_marker_moves_db_aside() {
        let (dir, backend) = setup_backend();
        drop(backend);
        insert_dummy_chunk(dir.path());
        let db_path = dir.path().join("castore.db");
        std::fs::write(recovery_marker_path(&db_path), "test").unwrap();

        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        let corrupt = backend.recover_from.clone().expect("db moved aside");
        assert!(corrupt.exists());
        assert!(!recovery_marker_path(&db_path).exists());
        // The copy resumes after a restart until it finishes.
        assert!(recover_from_marker_path(&db_path).exists());
        assert!(backend.integrity_verified());
        assert!(!backend.has_chunk(&[0u8; 32]).unwrap());
    }

    #[test]
    fn recovery_restores_rows_indexes_and_pragmas() {
        let (dir, backend) = setup_backend();
        drop(backend);
        insert_dummy_chunk(dir.path());
        let db_path = dir.path().join("castore.db");
        std::fs::write(recovery_marker_path(&db_path), "test").unwrap();

        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        // GC must wait for recovery.
        assert!(!backend.path_files_ready());

        let corrupt = backend.recover_from.clone().unwrap();
        backend.run_recovery(&corrupt);
        assert!(backend.has_chunk(&[0u8; 32]).unwrap());
        assert!(backend.path_files_ready());
        assert!(!recover_from_marker_path(&db_path).exists());

        let db = backend.db.lock().unwrap();
        let indexes: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN \
                 ('idx_path_files_file_digest', 'idx_file_chunks_digest', \
                 'idx_cas_paths_last_access')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 3);
        let sync: i64 = db
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sync, 2, "synchronous should be back to FULL");
    }

    #[test]
    fn blob_keyed_tables_are_without_rowid() {
        let (_dir, backend) = setup_backend();
        let db = backend.db.lock().unwrap();
        for table in ["chunks", "file_chunks", "path_files"] {
            let sql: String = db
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = ?1",
                    params![table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(sql.contains("WITHOUT ROWID"), "{table}: {sql}");
        }
        assert_eq!(stored_schema_version(&db), SCHEMA_VERSION);
    }

    #[test]
    fn recovery_copies_pack_locations_from_v2_source() {
        let (dir, backend) = setup_backend();
        let small = b"packed before corruption";
        let digest = backend.store_chunk(small).unwrap();
        drop(backend);
        let db_path = dir.path().join("castore.db");
        std::fs::write(recovery_marker_path(&db_path), "test").unwrap();

        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        let source = backend.recover_from.clone().unwrap();
        backend.run_recovery(&source);
        assert_eq!(
            backend.get_chunk_by_digest(&digest).unwrap().unwrap(),
            &small[..]
        );
    }

    /// Build a database with the v1 schema (small chunk data inline in
    /// `chunks.data`, rowid tables, no schema_version).
    fn create_v1_db(dir: &Path, inline: &[u8]) {
        let conn = Connection::open(dir.join("castore.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE _meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
             CREATE TABLE cas_paths (
                hash TEXT PRIMARY KEY, store_path TEXT NOT NULL, nar_hash TEXT NOT NULL,
                nar_size INTEGER NOT NULL, root_node BLOB NOT NULL,
                references_ TEXT NOT NULL DEFAULT '', signatures TEXT NOT NULL DEFAULT '',
                ca TEXT NOT NULL DEFAULT '', deriver TEXT NOT NULL DEFAULT '',
                added_at INTEGER NOT NULL, last_access INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE chunks (
                digest BLOB PRIMARY KEY, size INTEGER NOT NULL,
                ref_count INTEGER NOT NULL DEFAULT 1, zstd_level INTEGER DEFAULT NULL,
                disk_size INTEGER NOT NULL DEFAULT 0, data BLOB DEFAULT NULL);
             CREATE TABLE file_chunks (
                file_digest BLOB NOT NULL, chunk_index INTEGER NOT NULL,
                chunk_digest BLOB NOT NULL, chunk_size INTEGER NOT NULL,
                PRIMARY KEY (file_digest, chunk_index));
             CREATE TABLE directories (digest BLOB PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE path_files (
                path_hash TEXT NOT NULL, file_digest BLOB NOT NULL,
                PRIMARY KEY (path_hash, file_digest));
             INSERT INTO _meta VALUES ('clean_shutdown', 1);",
        )
        .unwrap();
        let digest = blake3::hash(inline);
        conn.execute(
            "INSERT INTO chunks (digest, size, data) VALUES (?1, ?2, ?3)",
            params![digest.as_bytes().as_slice(), inline.len() as i64, inline],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_chunks VALUES (?1, 0, ?1, ?2)",
            params![digest.as_bytes().as_slice(), inline.len() as i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cas_paths (hash, store_path, nar_hash, nar_size, root_node, added_at) \
             VALUES ('abc', '/nix/store/abc-x', 'sha256:00', 1, x'', 0)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v1_database_is_migrated_in_background() {
        let dir = tempfile::TempDir::new().unwrap();
        let inline = b"small chunk from a v1 database";
        create_v1_db(dir.path(), inline);
        let digest = *blake3::hash(inline).as_bytes();
        let open = || {
            CastoreBackend::new(
                dir.path().to_path_buf(),
                ChunkCompressionConfig::default(),
                false,
            )
            .unwrap()
        };

        let backend = open();
        let source = backend.recover_from.clone().expect("v1 db moved aside");
        assert!(source.to_string_lossy().contains("castore.db.v1-"));
        assert!(!backend.path_files_ready());
        assert!(!backend.has_chunk(&digest).unwrap());

        // Restarting before the copy finishes resumes it.
        drop(backend);
        let backend = open();
        assert_eq!(backend.recover_from.as_deref(), Some(source.as_path()));

        backend.run_recovery(&source);
        assert_eq!(
            backend.get_chunk_by_digest(&digest).unwrap().unwrap(),
            &inline[..]
        );
        assert_eq!(backend.total_paths().unwrap(), 1);
        assert!(backend.path_files_ready());

        // Done: the next start neither migrates nor resumes.
        drop(backend);
        let backend = open();
        assert!(backend.recover_from.is_none());
        assert_eq!(
            backend.get_chunk_by_digest(&digest).unwrap().unwrap(),
            &inline[..]
        );
        let db = backend.db.lock().unwrap();
        assert_eq!(stored_schema_version(&db), SCHEMA_VERSION);
    }

    #[test]
    fn rerunning_v1_copy_does_not_duplicate_pack_records() {
        let dir = tempfile::TempDir::new().unwrap();
        create_v1_db(dir.path(), b"copied twice");
        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        let source = backend.recover_from.clone().unwrap();
        recover_from_corrupt(&backend, &source).unwrap();
        let pack = dir.path().join("packs").join("pack-000001.dat");
        let len = std::fs::metadata(&pack).unwrap().len();
        recover_from_corrupt(&backend, &source).unwrap();
        assert_eq!(std::fs::metadata(&pack).unwrap().len(), len);
    }

    /// Times a v1 -> v2 copy. Run with
    /// `CAS_BENCH_CHUNKS=1000000 cargo test --release -p ekapkgs-serve
    /// bench_v1_migration -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark"]
    fn bench_v1_migration() {
        let n: u32 = std::env::var("CAS_BENCH_CHUNKS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100_000);
        let dir = tempfile::TempDir::new().unwrap();
        create_v1_db(dir.path(), b"seed");
        {
            let conn = Connection::open(dir.path().join("castore.db")).unwrap();
            conn.execute_batch("PRAGMA synchronous=OFF; BEGIN").unwrap();
            let mut ins = conn
                .prepare(
                    "INSERT OR IGNORE INTO chunks (digest, size, zstd_level, disk_size, data) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .unwrap();
            let mut fc = conn
                .prepare("INSERT INTO file_chunks VALUES (?1, 0, ?2, ?3)")
                .unwrap();
            for i in 0..n {
                // ~40% small chunks with inline data, like the real cache.
                let small = i % 5 < 2;
                let data: Vec<u8> = i.to_le_bytes().repeat(75 + (i % 175) as usize);
                let digest = if small {
                    *blake3::hash(&data).as_bytes()
                } else {
                    *blake3::hash(&i.to_le_bytes()).as_bytes()
                };
                ins.execute(params![
                    digest.as_slice(),
                    if small { data.len() as i64 } else { 65536 },
                    if small { None } else { Some(3) },
                    if small { 0 } else { 30000 },
                    if small { Some(data) } else { None },
                ])
                .unwrap();
                let file = blake3::hash(&(i + n).to_le_bytes());
                fc.execute(params![file.as_bytes().as_slice(), digest.as_slice(), 1])
                    .unwrap();
            }
            drop((ins, fc));
            conn.execute_batch("COMMIT").unwrap();
        }
        let backend = CastoreBackend::new(
            dir.path().to_path_buf(),
            ChunkCompressionConfig::default(),
            false,
        )
        .unwrap();
        let source = backend.recover_from.clone().unwrap();
        let t = Instant::now();
        let stats = recover_from_corrupt(&backend, &source).unwrap();
        let elapsed = t.elapsed();
        let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        eprintln!(
            "copied {} chunks + {} file_chunks in {elapsed:?}; v1 db {} MB -> v2 db {} MB + packs \
             {} MB",
            stats.chunks,
            stats.file_chunks,
            size(&source) / 1_000_000,
            size(&dir.path().join("castore.db")) / 1_000_000,
            size(&dir.path().join("packs/pack-000001.dat")) / 1_000_000,
        );
    }

    #[test]
    fn truncate_wal_empties_wal() {
        let (dir, backend) = setup_backend();
        for i in 0..200u32 {
            backend.store_chunk(&i.to_le_bytes()).unwrap();
        }
        let wal = dir.path().join("castore.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        backend.truncate_wal();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    #[test]
    fn quick_check_detects_garbage_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("bad.db");
        std::fs::write(&path, vec![0xAB; 8192]).unwrap();
        assert!(matches!(
            run_quick_check(&path, None),
            IntegrityResult::Corrupt(_)
        ));
    }

    #[test]
    fn put_and_get_nar_roundtrip() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "hello.txt".to_string(),
                    node: NarNode::Regular {
                        executable: false,
                        data: b"Hello, world!".to_vec(),
                    },
                },
                NarDirectoryEntry {
                    name: "script.sh".to_string(),
                    node: NarNode::Regular {
                        executable: true,
                        data: b"#!/bin/sh\necho hi\n".to_vec(),
                    },
                },
            ],
        };
        let original_nar = write_nar(&node);

        // Store.
        backend.put_nar("nar/abc123.nar", &original_nar).unwrap();

        // Retrieve.
        let retrieved = backend.get_nar("nar/abc123.nar").unwrap().unwrap();
        assert_eq!(original_nar, retrieved);
    }

    #[test]
    fn narinfo_metadata_roundtrip() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Regular {
            executable: false,
            data: b"test data".to_vec(),
        };
        let nar_data = write_nar(&node);

        // Store NAR first.
        backend.put_nar("nar/meta123.nar", &nar_data).unwrap();

        // Store narinfo.
        let nar_hash = sha256_hex(&nar_data);
        let narinfo = format!(
            "StorePath: /nix/store/meta123-test-1.0\nURL: nar/meta123.nar\nCompression: \
             none\nNarHash: sha256:{nar_hash}\nNarSize: {}\nReferences: meta123-test-1.0 \
             dep456-lib-1.0\nSig: key1:sig1==\n",
            nar_data.len()
        );
        backend.put_narinfo("meta123", &narinfo).unwrap();

        // Retrieve narinfo.
        let ni = backend.get_narinfo("meta123").unwrap().unwrap();
        assert_eq!(ni.store_path, "/nix/store/meta123-test-1.0");
        assert_eq!(ni.nar_hash, format!("sha256:{nar_hash}"));
        assert_eq!(ni.references.len(), 2);
        assert!(ni.signatures.contains(&"key1:sig1==".to_string()));

        // has_narinfo.
        assert!(backend.has_narinfo("meta123").unwrap());
        assert!(!backend.has_narinfo("nonexistent").unwrap());
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn narinfo_text(hash: &str, nar_hash: &str, nar_size: usize) -> String {
        format!(
            "StorePath: /nix/store/{hash}-test-1.0\nURL: nar/{hash}.nar\nCompression: \
             none\nNarHash: {nar_hash}\nNarSize: {nar_size}\nReferences: \n"
        )
    }

    #[test]
    fn narinfo_accepted_in_nix32_after_nar() {
        let (_dir, backend) = setup_backend();
        let nar_data = write_nar(&NarNode::Regular {
            executable: false,
            data: b"nix32 data".to_vec(),
        });
        backend.put_nar("nar/n32.nar", &nar_data).unwrap();

        // nix copy writes NarHash as `sha256:<nix32>`; the placeholder from
        // put_nar stored hex. They must compare equal.
        let digest = sha2::Digest::finalize(sha2::Digest::chain_update(
            <sha2::Sha256 as sha2::Digest>::new(),
            &nar_data,
        ));
        let nix32 = ekapkgs_nix::hash::nix32_encode(&digest);
        let narinfo = narinfo_text("n32", &format!("sha256:{nix32}"), nar_data.len());
        backend.put_narinfo("n32", &narinfo).unwrap();
    }

    #[test]
    fn narinfo_rejected_when_it_mismatches_stored_nar() {
        let (_dir, backend) = setup_backend();
        let nar_data = write_nar(&NarNode::Regular {
            executable: false,
            data: b"real data".to_vec(),
        });
        backend.put_nar("nar/bad1.nar", &nar_data).unwrap();

        let wrong = sha256_hex(b"something else");
        let narinfo = narinfo_text("bad1", &format!("sha256:{wrong}"), nar_data.len());
        assert!(backend.put_narinfo("bad1", &narinfo).is_err());
        // Wrong size, right hash.
        let narinfo = narinfo_text(
            "bad1",
            &format!("sha256:{}", sha256_hex(&nar_data)),
            nar_data.len() + 1,
        );
        assert!(backend.put_narinfo("bad1", &narinfo).is_err());
    }

    #[test]
    fn nar_rejected_when_it_mismatches_narinfo() {
        let (_dir, backend) = setup_backend();
        let nar_data = write_nar(&NarNode::Regular {
            executable: false,
            data: b"uploaded data".to_vec(),
        });
        let wrong = sha256_hex(b"something else");
        let narinfo = narinfo_text("bad2", &format!("sha256:{wrong}"), nar_data.len());
        backend.put_narinfo("bad2", &narinfo).unwrap();

        assert!(backend.put_nar("nar/bad2.nar", &nar_data).is_err());
        // The rejected upload must not have attached a root node.
        let root = backend.get_root_node("bad2").unwrap();
        assert!(root.is_none_or(|r| r.node.is_none()));
    }

    /// Generate a repeating byte pattern large enough to produce a disk chunk (>1K).
    fn large_test_data(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    #[test]
    fn chunk_deduplication() {
        let (_dir, backend) = setup_backend();

        // Two NARs with the same file content (>1K to avoid inlining).
        let shared_data = large_test_data(42, 2048);

        let node1 = NarNode::Regular {
            executable: false,
            data: shared_data.clone(),
        };
        let node2 = NarNode::Regular {
            executable: false,
            data: shared_data,
        };

        let nar1 = write_nar(&node1);
        let nar2 = write_nar(&node2);

        backend.put_nar("nar/pkg1.nar", &nar1).unwrap();
        backend.put_nar("nar/pkg2.nar", &nar2).unwrap();

        // Both should have the same root node digest since they're identical.
        let root1 = backend.get_root_node("pkg1").unwrap().unwrap();
        let root2 = backend.get_root_node("pkg2").unwrap().unwrap();
        assert_eq!(root1, root2);

        // Count chunk files — should be 1 since the data is identical.
        let chunk_count = count_chunk_files(&backend.root);
        assert_eq!(chunk_count, 1);
    }

    #[test]
    fn get_chunk_by_digest_works() {
        let (_dir, backend) = setup_backend();

        let data = b"chunk test data";
        let digest = backend.store_chunk(data).unwrap();

        let retrieved = backend.get_chunk_by_digest(&digest).unwrap().unwrap();
        assert_eq!(retrieved, &data[..]);
    }

    #[test]
    fn get_missing_chunk_returns_none() {
        let (_dir, backend) = setup_backend();

        let missing = [0u8; 32];
        assert!(backend.get_chunk_by_digest(&missing).unwrap().is_none());
    }

    #[test]
    fn symlink_roundtrip() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Symlink {
            target: "/nix/store/abc123-target".to_string(),
        };
        let nar_data = write_nar(&node);

        backend.put_nar("nar/sym123.nar", &nar_data).unwrap();
        let retrieved = backend.get_nar("nar/sym123.nar").unwrap().unwrap();
        assert_eq!(nar_data, retrieved);
    }

    #[test]
    fn nested_directory_roundtrip() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "bin".to_string(),
                    node: NarNode::Directory {
                        entries: vec![NarDirectoryEntry {
                            name: "hello".to_string(),
                            node: NarNode::Regular {
                                executable: true,
                                data: b"ELF binary data here".to_vec(),
                            },
                        }],
                    },
                },
                NarDirectoryEntry {
                    name: "lib".to_string(),
                    node: NarNode::Directory {
                        entries: vec![NarDirectoryEntry {
                            name: "libfoo.so".to_string(),
                            node: NarNode::Regular {
                                executable: false,
                                data: b"shared library data".to_vec(),
                            },
                        }],
                    },
                },
                NarDirectoryEntry {
                    name: "share".to_string(),
                    node: NarNode::Symlink {
                        target: "../lib".to_string(),
                    },
                },
            ],
        };
        let nar_data = write_nar(&node);

        backend.put_nar("nar/nested123.nar", &nar_data).unwrap();
        let retrieved = backend.get_nar("nar/nested123.nar").unwrap().unwrap();
        assert_eq!(nar_data, retrieved);
    }

    #[test]
    fn walk_cas_trees_works() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Regular {
            executable: false,
            data: b"some file content".to_vec(),
        };
        let nar_data = write_nar(&node);
        backend.put_nar("nar/walk123.nar", &nar_data).unwrap();

        // With empty have set, all chunks should be missing.
        let empty = ChunkHaveCheck::Exact(HashSet::new());
        let (missing, dirs, file_maps) = backend.walk_cas_trees(&["walk123"], &empty).unwrap();
        assert!(!missing.is_empty());
        // A single file has no directories.
        assert!(dirs.is_empty());
        // Should have one file-to-chunk mapping.
        assert_eq!(file_maps.len(), 1);

        // With all chunks in have set, nothing should be missing.
        let have: HashSet<[u8; 32]> = missing
            .iter()
            .filter_map(|cm| {
                cm.digest
                    .as_ref()
                    .and_then(|d| d.digest.as_slice().try_into().ok())
            })
            .collect();
        let have_check = ChunkHaveCheck::Exact(have);
        let (missing2, ..) = backend.walk_cas_trees(&["walk123"], &have_check).unwrap();
        assert!(missing2.is_empty());
    }

    #[test]
    fn supports_cas_returns_true() {
        let (_dir, backend) = setup_backend();
        assert!(backend.supports_cas());
    }

    fn count_chunk_files(root: &Path) -> usize {
        let chunks_dir = root.join("chunks");
        if !chunks_dir.exists() {
            return 0;
        }
        walkdir(&chunks_dir)
    }

    fn walkdir(path: &Path) -> usize {
        let mut count = 0;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    count += walkdir(&path);
                } else if path.extension().is_some_and(|e| e == "chunk") {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn evict_path_removes_exclusive_chunks() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Regular {
            executable: false,
            data: large_test_data(1, 2048),
        };
        let nar_data = write_nar(&node);
        backend.put_nar("nar/evict1.nar", &nar_data).unwrap();

        assert!(backend.has_narinfo("evict1").unwrap());
        assert!(count_chunk_files(&backend.root) > 0);

        let freed = backend.evict_path("evict1").unwrap();
        assert!(freed > 0);
        assert!(!backend.has_narinfo("evict1").unwrap());
        assert_eq!(count_chunk_files(&backend.root), 0);
    }

    #[test]
    fn evict_path_preserves_shared_chunks() {
        let (_dir, backend) = setup_backend();

        let shared_data = large_test_data(2, 2048);

        let node1 = NarNode::Regular {
            executable: false,
            data: shared_data.clone(),
        };
        let node2 = NarNode::Regular {
            executable: false,
            data: shared_data,
        };

        let nar1 = write_nar(&node1);
        let nar2 = write_nar(&node2);

        backend.put_nar("nar/shared1.nar", &nar1).unwrap();
        backend.put_nar("nar/shared2.nar", &nar2).unwrap();

        let chunks_before = count_chunk_files(&backend.root);
        assert!(chunks_before > 0);

        // Evict one — shared chunk should remain.
        let freed = backend.evict_path("shared1").unwrap();
        assert_eq!(freed, 0); // Chunk still referenced by shared2.
        assert!(!backend.has_narinfo("shared1").unwrap());
        assert!(backend.has_narinfo("shared2").unwrap());
        assert_eq!(count_chunk_files(&backend.root), chunks_before);

        // Evict the other — now the chunk is orphaned.
        let freed = backend.evict_path("shared2").unwrap();
        assert!(freed > 0);
        assert_eq!(count_chunk_files(&backend.root), 0);
    }

    #[test]
    fn evict_path_handles_directory_nar() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "a.txt".to_string(),
                    node: NarNode::Regular {
                        executable: false,
                        data: large_test_data(10, 2048),
                    },
                },
                NarDirectoryEntry {
                    name: "b.txt".to_string(),
                    node: NarNode::Regular {
                        executable: true,
                        data: large_test_data(20, 2048),
                    },
                },
            ],
        };
        let nar_data = write_nar(&node);
        backend.put_nar("nar/dir1.nar", &nar_data).unwrap();

        assert!(backend.has_narinfo("dir1").unwrap());
        let chunks_before = count_chunk_files(&backend.root);
        assert_eq!(chunks_before, 2); // Two files = two disk chunks.

        let freed = backend.evict_path("dir1").unwrap();
        assert!(freed > 0);
        assert!(!backend.has_narinfo("dir1").unwrap());
        assert_eq!(count_chunk_files(&backend.root), 0);
    }

    #[test]
    fn evict_nonexistent_path_returns_zero() {
        let (_dir, backend) = setup_backend();
        let freed = backend.evict_path("nonexistent").unwrap();
        assert_eq!(freed, 0);
    }

    #[test]
    fn update_access_sets_last_access() {
        let (_dir, backend) = setup_backend();

        let node = NarNode::Regular {
            executable: false,
            data: b"access test".to_vec(),
        };
        let nar_data = write_nar(&node);
        backend.put_nar("nar/acc1.nar", &nar_data).unwrap();

        backend.update_access(&["acc1".to_owned()]);

        let db = backend.db.lock().expect("db lock");
        let last_access: i64 = db
            .query_row(
                "SELECT last_access FROM cas_paths WHERE hash = 'acc1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(last_access > 0);
    }

    #[test]
    fn total_chunk_bytes_and_paths() {
        let (_dir, backend) = setup_backend();

        assert_eq!(backend.total_chunk_bytes().unwrap(), 0);
        assert_eq!(backend.total_paths().unwrap(), 0);

        let node = NarNode::Regular {
            executable: false,
            data: b"metrics test data".to_vec(),
        };
        let nar_data = write_nar(&node);
        backend.put_nar("nar/met1.nar", &nar_data).unwrap();

        assert!(backend.total_chunk_bytes().unwrap() > 0);
        assert_eq!(backend.total_paths().unwrap(), 1);
    }

    #[test]
    fn paths_by_access_asc_returns_ordered() {
        let (_dir, backend) = setup_backend();

        let node1 = NarNode::Regular {
            executable: false,
            data: b"path one".to_vec(),
        };
        let node2 = NarNode::Regular {
            executable: false,
            data: b"path two".to_vec(),
        };

        backend.put_nar("nar/ord1.nar", &write_nar(&node1)).unwrap();
        backend.put_nar("nar/ord2.nar", &write_nar(&node2)).unwrap();

        // Set distinguishable access times directly. update_access now
        // quantizes to 1-hour granularity, so paths created in the same
        // second would get the same timestamp.
        {
            let db = backend.db.lock().expect("db lock");
            db.execute(
                "UPDATE cas_paths SET last_access = 1000 WHERE hash = 'ord1'",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE cas_paths SET last_access = 2000 WHERE hash = 'ord2'",
                [],
            )
            .unwrap();
        }

        let paths = backend.paths_by_access_asc().unwrap();
        assert_eq!(paths.len(), 2);
        // ord1 should come first (older access).
        assert_eq!(paths[0].0, "ord1");
        assert_eq!(paths[1].0, "ord2");
    }

    #[test]
    fn small_chunk_stored_in_pack() {
        let (_dir, backend) = setup_backend();

        // Small data (<1K) goes into a pack — no chunk file on disk.
        let small_data = b"tiny chunk";
        let digest = backend.store_chunk(small_data).unwrap();
        assert_eq!(count_chunk_files(&backend.root), 0);
        let pack_id: Option<i64> = backend
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT pack_id FROM chunks WHERE digest = ?1",
                params![digest.as_slice()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pack_id.is_some());

        // Storing it again doesn't append a second record.
        let pack = backend.root.join("packs").join("pack-000001.dat");
        let len = std::fs::metadata(&pack).unwrap().len();
        backend.store_chunk(small_data).unwrap();
        assert_eq!(std::fs::metadata(&pack).unwrap().len(), len);

        // Should still be readable.
        let retrieved = backend.get_chunk_by_digest(&digest).unwrap().unwrap();
        assert_eq!(retrieved, &small_data[..]);

        // has_chunk should return true.
        assert!(backend.has_chunk(&digest).unwrap());
    }

    #[test]
    fn large_chunk_compressed_on_disk() {
        let (_dir, backend) = setup_backend();

        // Compressible data (>1K, repetitive pattern).
        let data = vec![0xABu8; 4096];
        let digest = backend.store_chunk(&data).unwrap();

        // Should be on disk (1 file).
        assert_eq!(count_chunk_files(&backend.root), 1);

        // File should be smaller than original (compressed).
        let hex = hex_encode(&digest);
        let path = backend.chunk_path(&hex);
        let disk_size = std::fs::metadata(&path).unwrap().len();
        assert!(disk_size < data.len() as u64);

        // Should decompress to original data.
        let retrieved = backend.get_chunk_by_digest(&digest).unwrap().unwrap();
        assert_eq!(retrieved, &data[..]);
    }

    #[test]
    fn incompressible_chunk_stored_raw() {
        let (_dir, backend) = setup_backend();

        // Random-looking data that won't compress.
        let data: Vec<u8> = (0..2048)
            .map(|i| {
                let x = (i as u64)
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (x >> 33) as u8
            })
            .collect();
        let digest = backend.store_chunk(&data).unwrap();

        assert_eq!(count_chunk_files(&backend.root), 1);

        let retrieved = backend.get_chunk_by_digest(&digest).unwrap().unwrap();
        assert_eq!(retrieved, &data[..]);
    }

    #[test]
    fn inline_chunk_nar_roundtrip() {
        let (_dir, backend) = setup_backend();

        // Small file content that will be inlined.
        let node = NarNode::Regular {
            executable: false,
            data: b"small file".to_vec(),
        };
        let nar_data = write_nar(&node);

        backend.put_nar("nar/small1.nar", &nar_data).unwrap();

        // No chunk files on disk.
        assert_eq!(count_chunk_files(&backend.root), 0);

        // NAR should still roundtrip correctly.
        let retrieved = backend.get_nar("nar/small1.nar").unwrap().unwrap();
        assert_eq!(nar_data, retrieved);
    }

    /// Pseudo-random bytes (xorshift), so FastCDC finds content-defined cut
    /// points instead of cutting everything at the maximum size.
    fn random_data(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// Yields at most `n` bytes per read, like a slow network body.
    struct TrickleReader<'a> {
        data: &'a [u8],
        n: usize,
    }

    impl std::io::Read for TrickleReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.n.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn stream_chunking_matches_in_memory_fastcdc() {
        let data = random_data(7, 3 * 1024 * 1024 + 12345);
        let in_memory: Vec<(u64, usize)> =
            fastcdc::v2020::FastCDC::new(&data, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX)
                .map(|c| (c.offset as u64, c.length))
                .collect();
        let mut reader = TrickleReader {
            data: &data,
            n: 4093,
        };
        let streamed: Vec<(u64, usize)> =
            fastcdc::v2020::StreamCDC::new(&mut reader, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX)
                .map(|c| {
                    let c = c.unwrap();
                    (c.offset, c.length)
                })
                .collect();
        assert!(in_memory.len() > 10);
        assert_eq!(streamed, in_memory);
    }

    #[test]
    fn put_nar_from_trickled_reader_matches_put_nar() {
        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "big".to_owned(),
                    node: NarNode::Regular {
                        executable: false,
                        data: random_data(3, 1024 * 1024),
                    },
                },
                NarDirectoryEntry {
                    name: "small".to_owned(),
                    node: NarNode::Regular {
                        executable: true,
                        data: b"tiny".to_vec(),
                    },
                },
            ],
        };
        let nar = write_nar(&node);

        let (_d1, a) = setup_backend();
        a.put_nar("nar/aaaa.nar", &nar).unwrap();
        let (_d2, b) = setup_backend();
        b.put_nar_from("nar/aaaa.nar", &mut TrickleReader { data: &nar, n: 3 })
            .unwrap();

        assert_eq!(
            a.get_root_node("aaaa").unwrap(),
            b.get_root_node("aaaa").unwrap()
        );
        assert_eq!(b.get_nar("nar/aaaa.nar").unwrap().unwrap(), nar);
        let ni = b.get_narinfo("aaaa").unwrap().unwrap();
        assert_eq!(ni.nar_size, nar.len() as u64);
        assert_eq!(
            ni.nar_hash,
            format!("sha256:{}", {
                use sha2::Digest;
                sha2::Sha256::digest(&nar)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            })
        );
    }

    #[test]
    fn truncated_upload_stores_nothing() {
        let (_dir, backend) = setup_backend();
        let nar = write_nar(&NarNode::Regular {
            executable: false,
            data: random_data(5, 200_000),
        });
        assert!(
            backend
                .put_nar("nar/trunc.nar", &nar[..nar.len() / 2])
                .is_err()
        );
        assert!(!backend.has_narinfo("trunc").unwrap());
        assert_eq!(backend.total_paths().unwrap(), 0);
    }

    #[test]
    fn commit_fails_when_reused_chunk_was_collected() {
        let (_dir, backend) = setup_backend();
        let rows = IngestRows {
            existing_chunks: vec![[9u8; 32]],
            ..IngestRows::default()
        };
        let root = CaNode { node: None };
        let err = backend
            .commit_ingest("gone", &root, &rows, "00", 0)
            .unwrap_err();
        assert!(err.to_string().contains("garbage-collected"), "{err}");
        assert!(!backend.has_narinfo("gone").unwrap());
    }

    #[test]
    fn orphan_chunk_file_is_rewritten() {
        let (_dir, backend) = setup_backend();
        // Under CHUNK_MIN, so the file is a single chunk file.
        let data = random_data(11, 8_000);
        let digest = *blake3::hash(&data).as_bytes();
        // An orphan left by a failed upload: a file with no row, holding
        // garbage.
        let path = backend.chunk_path(&hex_encode(&digest));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"garbage").unwrap();

        let nar = write_nar(&NarNode::Regular {
            executable: false,
            data: data.clone(),
        });
        backend.put_nar("nar/orphan.nar", &nar).unwrap();
        assert_eq!(
            backend.get_chunk_by_digest(&digest).unwrap().unwrap(),
            data.as_slice()
        );
    }
}
