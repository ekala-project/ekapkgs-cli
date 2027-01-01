//! Background tasks (warmup, integrity check, recovery, backfill, WAL maintenance)
//! and shutdown.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use ekapkgs_protocol::ekapkgs::v1::CaNode;
use prost::Message;
use rusqlite::params;

use super::db::{
    EXIT_DB_CORRUPT, IntegrityResult, SHUTDOWN_CHECKPOINT_BUSY_MS, WalCheckpoint, file_len,
    mark_clean, recover_from_marker_path, recovery_marker_path, run_quick_check, wal_path,
};
use super::recovery::recover_from_corrupt;
use super::{CastoreBackend, PROGRESS_INTERVAL};

impl CastoreBackend {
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

    pub(super) fn run_recovery(&self, source: &Path) {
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
                // Keyset pagination: each batch starts after the last hash
                // of the previous one, so a batch costs the same however far
                // into the table it is (OFFSET rescans every skipped row).
                let mut after = String::new();
                let mut total: usize = 0;
                let mut last_log = Instant::now();

                loop {
                    // Read a batch of paths from a reader connection. A row
                    // whose root_node can't be read still advances the cursor.
                    let batch: Vec<(String, Option<Vec<u8>>)> = {
                        let db = backend.acquire_reader();
                        let mut stmt = db
                            .prepare_cached(
                                "SELECT hash, root_node FROM cas_paths WHERE hash > ?1 ORDER BY \
                                 hash LIMIT ?2",
                            )
                            .unwrap_or_else(|e| panic!("backfill prepare: {e}"));
                        let rows = stmt
                            .query_map(params![after, BATCH_SIZE as i64], |row| {
                                Ok((row.get(0)?, row.get(1).ok()))
                            })
                            .unwrap_or_else(|e| panic!("backfill query: {e}"));
                        rows.filter_map(std::result::Result::ok).collect()
                    };

                    let Some((last, _)) = batch.last() else {
                        break;
                    };
                    after.clone_from(last);

                    // Process and write through the write connection in a
                    // short transaction.
                    {
                        let db = backend.db.lock().expect("backfill write lock");
                        let tx = db.unchecked_transaction().expect("backfill tx");
                        for (hash, root_bytes) in &batch {
                            let Some(root_bytes) = root_bytes else {
                                continue;
                            };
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
    pub(super) fn truncate_wal(&self) {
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
    pub(super) fn is_shutting_down(&self) -> bool {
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
}
