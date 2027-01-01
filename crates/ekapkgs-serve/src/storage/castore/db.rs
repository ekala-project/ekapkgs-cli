//! SQLite database handling: pragmas, opening, markers, integrity check, WAL helpers,
//! schema and migrations.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use rusqlite::{Connection, params};

use super::SCHEMA_VERSION;

// --- Database helpers ---

/// Open a read-only database connection for the reader pool.
///
/// Skips the integrity check (already done by the write connection at startup)
/// and uses lighter pragmas since readers don't write.
pub(super) fn open_db_reader(path: &Path) -> color_eyre::Result<Connection> {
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
pub(super) const SHUTDOWN_CHECKPOINT_BUSY_MS: u32 = 10_000;

/// Outcome of a TRUNCATE checkpoint: SQLite's busy flag (0 = WAL reset) and
/// the WAL size before and after.
pub(super) struct WalCheckpoint {
    pub(super) result: rusqlite::Result<i64>,
    pub(super) before: u64,
    pub(super) after: u64,
}

/// Path of the WAL file for a database.
pub(super) fn wal_path(db_path: &Path) -> PathBuf {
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
pub(super) fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// Result of opening a database: the live connection plus an optional path to
/// a database whose rows still need copying into it.
pub(super) struct OpenDbResult {
    pub(super) conn: Connection,
    /// When set, background recovery copies rows from this database (corrupt,
    /// or an older schema) into the live one.
    pub(super) recover_from: Option<PathBuf>,
    /// When `true`, the `path_files` table needs to be backfilled in the
    /// background.
    pub(super) needs_backfill: bool,
    /// When `true`, the previous instance did not shut down cleanly and the
    /// background integrity check should run.
    pub(super) needs_integrity_check: bool,
}

/// Exit status used when the background integrity check finds corruption.
pub(super) const EXIT_DB_CORRUPT: i32 = 75;

/// Standard PRAGMAs applied to every writable connection.
///
/// `journal_size_limit` shrinks the WAL back to 64 MiB whenever it is reset,
/// so one burst of writes doesn't leave a multi-GB WAL behind.
pub(super) const WRITER_PRAGMAS: &str = "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA \
                                         foreign_keys=ON;PRAGMA busy_timeout=5000;PRAGMA \
                                         cache_size=-65536;PRAGMA mmap_size=1073741824;PRAGMA \
                                         journal_size_limit=67108864";

/// Page cache limit set by `WRITER_PRAGMAS` (`cache_size=-65536`).
pub(super) const WRITER_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Page cache limit set by `open_db_reader` (`cache_size=-16384`).
///
/// Kept small: every reader caches pages separately, so the same hot pages
/// were held up to 16 times, while the kernel's page cache already keeps one
/// shared, reclaimable copy that a cache miss reads from.
pub(super) const READER_CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// The page cache limit of `conn` in bytes, from `PRAGMA cache_size`
/// (negative values are KiB, positive values are pages).
pub(super) fn page_cache_limit(conn: &Connection) -> Option<u64> {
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
pub(super) fn recovery_marker_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.as_os_str().to_owned();
    p.push(".needs-recovery");
    PathBuf::from(p)
}

/// Marker file naming a database that background recovery is copying rows
/// from. It survives restarts, so an interrupted copy resumes on the next
/// start, and is removed once the copy finishes.
pub(super) fn recover_from_marker_path(db_path: &Path) -> PathBuf {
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
pub(super) fn stored_schema_version(conn: &Connection) -> i64 {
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
pub(super) fn open_db(path: &Path) -> color_eyre::Result<OpenDbResult> {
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

pub(super) enum IntegrityResult {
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
pub(super) fn run_quick_check(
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
pub(super) fn mark_clean(conn: &Connection) {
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

/// Secondary indexes that only GC reads. Recovery drops them while bulk
/// loading (maintaining them per row is most of the insert cost) and builds
/// them once at the end; GC is held off until then via `path_files_ready`.
pub(super) const GC_INDEXES: &str = "CREATE INDEX IF NOT EXISTS idx_path_files_file_digest ON \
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

/// Create the current-schema tables if they don't exist. Only called on new
/// or current-schema databases; v1 databases are copied, never upgraded in
/// place. The GC indexes are created separately (`GC_INDEXES`).
pub(super) fn create_tables(conn: &Connection) -> color_eyre::Result<()> {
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
pub(super) fn chunk_row_exists(conn: &Connection, digest: &[u8; 32]) -> rusqlite::Result<bool> {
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
pub(super) fn path_files_needs_backfill(conn: &Connection) -> bool {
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
pub(super) fn migrate_dirs_to_db(conn: &Connection, dirs_path: &Path) -> color_eyre::Result<()> {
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
