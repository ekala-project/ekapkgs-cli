//! Copying rows from a corrupt or older-schema database into the live one.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use data_encoding::HEXLOWER;
use ekapkgs_protocol::ekapkgs::v1::CaNode;
use prost::Message;
use rusqlite::{Connection, params};

use super::db::{GC_INDEXES, WRITER_PRAGMAS, chunk_row_exists};
use super::{CastoreBackend, PROGRESS_INTERVAL};
use crate::storage::pack;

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

pub(super) struct RecoveryStats {
    pub(super) paths: u64,
    pub(super) chunks: u64,
    pub(super) file_chunks: u64,
    pub(super) directories: u64,
    pub(super) errors: u64,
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
pub(super) fn recover_from_corrupt(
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

    copy_table(
        backend,
        &src,
        "chunks",
        chunk_query,
        &mut stats,
        |s| s.chunks,
        |row| {
            Ok(ChunkRow {
                digest: row.get(0)?,
                size: row.get(1).unwrap_or(0),
                ref_count: row.get(2).unwrap_or(1),
                zstd_level: row.get(3).unwrap_or(None),
                disk_size: row.get(4).unwrap_or(0),
                data: row.get(5).unwrap_or(None),
                pack_id: row.get(6).unwrap_or(None),
                pack_offset: row.get(7).unwrap_or(None),
            })
        },
        |db, buf, stats| {
            let mut ins = db.prepare_cached(
                "INSERT OR IGNORE INTO chunks (digest, size, ref_count, zstd_level, disk_size, \
                 pack_id, pack_offset) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for row in buf {
                let mut pack_id = row.pack_id;
                let mut pack_offset = row.pack_offset;
                let mut disk_size = row.disk_size;
                if let Some(data) = &row.data {
                    let Ok(digest) = <[u8; 32]>::try_from(row.digest.as_slice()) else {
                        stats.errors += 1;
                        continue;
                    };
                    // Already copied (resumed run): appending again would
                    // only leave a dead pack record.
                    if chunk_row_exists(db, &digest)? {
                        stats.chunks += 1;
                        continue;
                    }
                    if blake3::hash(data).as_bytes() != &digest {
                        tracing::debug!("skip chunk {}: data mismatch", HEXLOWER.encode(&digest));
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
            Ok(())
        },
    )?;

    // --- Recover file_chunks table ---
    copy_table(
        backend,
        &src,
        "file_chunks",
        "SELECT file_digest, chunk_index, chunk_digest, chunk_size FROM file_chunks",
        &mut stats,
        |s| s.file_chunks,
        |row| {
            let file_digest: Vec<u8> = row.get(0)?;
            let chunk_index: i64 = row.get(1).unwrap_or(0);
            let chunk_digest: Vec<u8> = row.get(2)?;
            let chunk_size: i64 = row.get(3).unwrap_or(0);
            Ok((file_digest, chunk_index, chunk_digest, chunk_size))
        },
        |db, buf, stats| {
            let mut ins = db.prepare_cached(
                "INSERT OR IGNORE INTO file_chunks (file_digest, chunk_index, chunk_digest, \
                 chunk_size) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (file_digest, chunk_index, chunk_digest, chunk_size) in buf {
                if ins
                    .execute(params![file_digest, chunk_index, chunk_digest, chunk_size])
                    .is_ok()
                {
                    stats.file_chunks += 1;
                } else {
                    stats.errors += 1;
                }
            }
            Ok(())
        },
    )?;

    // --- Recover directories table ---
    copy_table(
        backend,
        &src,
        "directories",
        "SELECT digest, data FROM directories",
        &mut stats,
        |s| s.directories,
        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
        |db, buf, stats| {
            let mut ins = db.prepare_cached(
                "INSERT OR IGNORE INTO directories (digest, data) VALUES (?1, ?2)",
            )?;
            for (digest, data) in buf {
                if ins.execute(params![digest, data]).is_ok() {
                    stats.directories += 1;
                } else {
                    stats.errors += 1;
                }
            }
            Ok(())
        },
    )?;

    // --- Recover cas_paths table ---
    struct CasPathRow {
        hash: String,
        store_path: String,
        nar_hash: String,
        nar_size: i64,
        root_node: Vec<u8>,
        references: String,
        signatures: String,
        ca: String,
        deriver: String,
        added_at: i64,
        last_access: i64,
    }

    copy_table(
        backend,
        &src,
        "cas_paths",
        "SELECT hash, store_path, nar_hash, nar_size, root_node, references_, signatures, ca, \
         deriver, added_at, last_access FROM cas_paths",
        &mut stats,
        |s| s.paths,
        |row| {
            Ok(CasPathRow {
                hash: row.get(0)?,
                store_path: row.get(1).unwrap_or_default(),
                nar_hash: row.get(2).unwrap_or_default(),
                nar_size: row.get(3).unwrap_or(0),
                root_node: row.get(4)?,
                references: row.get(5).unwrap_or_default(),
                signatures: row.get(6).unwrap_or_default(),
                ca: row.get(7).unwrap_or_default(),
                deriver: row.get(8).unwrap_or_default(),
                added_at: row.get(9).unwrap_or(0),
                last_access: row.get(10).unwrap_or(0),
            })
        },
        |db, buf, stats| {
            let mut ins = db.prepare_cached(
                "INSERT OR IGNORE INTO cas_paths (hash, store_path, nar_hash, nar_size, \
                 root_node, references_, signatures, ca, deriver, added_at, last_access) VALUES \
                 (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            let mut ins_pf = db.prepare_cached(
                "INSERT OR IGNORE INTO path_files (path_hash, file_digest) VALUES (?1, ?2)",
            )?;
            for row in buf {
                if ins
                    .execute(params![
                        row.hash,
                        row.store_path,
                        row.nar_hash,
                        row.nar_size,
                        row.root_node,
                        row.references,
                        row.signatures,
                        row.ca,
                        row.deriver,
                        row.added_at,
                        row.last_access
                    ])
                    .is_ok()
                {
                    stats.paths += 1;
                    // Populate path_files for GC reference tracking.
                    if let Ok(root_ca) = CaNode::decode(row.root_node.as_slice()) {
                        let mut fds = HashSet::new();
                        CastoreBackend::collect_file_digests_from_tree(db, &root_ca, &mut fds);
                        for fd in &fds {
                            let _ = ins_pf.execute(params![row.hash, fd.as_slice()]);
                        }
                    }
                } else {
                    stats.errors += 1;
                }
            }
            Ok(())
        },
    )?;

    Ok(stats)
}

/// Copy one table from the recovery source into the live database.
///
/// Rows are read from the source without holding the write lock, buffered
/// into batches, then flushed to the live DB in short transactions, which
/// keeps the write lock free for incoming requests. `read_row` fails when a
/// required column can't be read: that row is skipped and counted as an
/// error. Rows on corrupt pages fail to step; after
/// `MAX_CONSECUTIVE_ERRORS` of those in a row the table's B-tree is probably
/// destroyed and the copy of this table stops. `write_batch` runs inside the
/// batch's transaction and counts copied rows in `stats`; `copied` reads
/// that count back for progress logging.
#[allow(clippy::too_many_arguments)]
fn copy_table<T>(
    backend: &CastoreBackend,
    src: &Connection,
    table: &'static str,
    query: &str,
    stats: &mut RecoveryStats,
    copied: fn(&RecoveryStats) -> u64,
    read_row: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    mut write_batch: impl FnMut(&Connection, &[T], &mut RecoveryStats) -> color_eyre::Result<()>,
) -> color_eyre::Result<()> {
    const BATCH_SIZE: usize = 5_000;
    const MAX_CONSECUTIVE_ERRORS: u32 = 100;

    let mut progress = TableProgress::start(table);
    if let Ok(mut stmt) = src.prepare(query) {
        if let Ok(mut rows) = stmt.query([]) {
            let mut buf: Vec<T> = Vec::with_capacity(BATCH_SIZE);
            let mut consecutive_errs = 0u32;
            let mut done = false;
            while !done {
                // Read phase: no write lock held.
                buf.clear();
                while buf.len() < BATCH_SIZE {
                    match rows.next() {
                        Ok(Some(row)) => {
                            consecutive_errs = 0;
                            match read_row(row) {
                                Ok(r) => buf.push(r),
                                Err(e) => {
                                    stats.errors += 1;
                                    tracing::debug!("skip {table} row: {e}");
                                },
                            }
                        },
                        Ok(None) => {
                            done = true;
                            break;
                        },
                        Err(e) => {
                            stats.errors += 1;
                            consecutive_errs += 1;
                            tracing::debug!("skipping corrupt {table} row: {e}");
                            if consecutive_errs >= MAX_CONSECUTIVE_ERRORS {
                                tracing::warn!(
                                    "too many consecutive errors in {table} table, stopping"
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
                    write_batch(&db, &buf, stats)?;
                    db.execute_batch("COMMIT")?;
                    progress.batch(copied(stats), stats.errors);
                }
            }
        }
    }
    progress.finish(copied(stats));
    Ok(())
}
