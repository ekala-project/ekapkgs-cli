use std::path::Path;
use std::sync::Arc;

use ekapkgs_nix::decompose::{CHUNK_AVG, CHUNK_MIN};
use ekapkgs_nix::nar::{NarDirectoryEntry, NarNode, write_nar};

use super::db::{
    IntegrityResult, READER_CACHE_BYTES, WRITER_CACHE_BYTES, WRITER_PRAGMAS, create_tables,
    file_len, open_db_reader, page_cache_limit, path_files_needs_backfill,
    recover_from_marker_path, recovery_marker_path, run_quick_check, stored_schema_version,
    wal_path,
};
use super::ingest::IngestRows;
use super::recovery::recover_from_corrupt;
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
        "INSERT INTO cas_paths (hash, store_path, nar_hash, nar_size, root_node, added_at) VALUES \
         ('h', '/nix/store/h-x', 'sha256:x', 1, x'00', 0)",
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
             ('idx_path_files_file_digest', 'idx_file_chunks_digest', 'idx_cas_paths_last_access')",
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
        "INSERT INTO cas_paths (hash, store_path, nar_hash, nar_size, root_node, added_at) VALUES \
         ('abc', '/nix/store/abc-x', 'sha256:00', 1, x'', 0)",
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
                "INSERT OR IGNORE INTO chunks (digest, size, zstd_level, disk_size, data) VALUES \
                 (?1, ?2, ?3, ?4, ?5)",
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
        "copied {} chunks + {} file_chunks in {elapsed:?}; v1 db {} MB -> v2 db {} MB + packs {} \
         MB",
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
                name: "hello.txt".to_owned(),
                node: NarNode::Regular {
                    executable: false,
                    data: b"Hello, world!".to_vec(),
                },
            },
            NarDirectoryEntry {
                name: "script.sh".to_owned(),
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
    assert!(ni.signatures.contains(&"key1:sig1==".to_owned()));

    // has_narinfo.
    assert!(backend.has_narinfo("meta123").unwrap());
    assert!(!backend.has_narinfo("nonexistent").unwrap());
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    HEXLOWER.encode(&sha2::Sha256::digest(data))
}

fn narinfo_text(hash: &str, nar_hash: &str, nar_size: usize) -> String {
    format!(
        "StorePath: /nix/store/{hash}-test-1.0\nURL: nar/{hash}.nar\nCompression: none\nNarHash: \
         {nar_hash}\nNarSize: {nar_size}\nReferences: \n"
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
        target: "/nix/store/abc123-target".to_owned(),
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
                name: "bin".to_owned(),
                node: NarNode::Directory {
                    entries: vec![NarDirectoryEntry {
                        name: "hello".to_owned(),
                        node: NarNode::Regular {
                            executable: true,
                            data: b"ELF binary data here".to_vec(),
                        },
                    }],
                },
            },
            NarDirectoryEntry {
                name: "lib".to_owned(),
                node: NarNode::Directory {
                    entries: vec![NarDirectoryEntry {
                        name: "libfoo.so".to_owned(),
                        node: NarNode::Regular {
                            executable: false,
                            data: b"shared library data".to_vec(),
                        },
                    }],
                },
            },
            NarDirectoryEntry {
                name: "share".to_owned(),
                node: NarNode::Symlink {
                    target: "../lib".to_owned(),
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
    let root = backend.get_root_node("walk123").unwrap().unwrap();
    let (missing, dirs, file_maps) = backend.walk_cas_trees([&root], &empty).unwrap();
    assert!(!missing.is_empty());
    // A single file has no directories.
    assert!(dirs.is_empty());
    // Should have one file-to-chunk mapping.
    assert_eq!(file_maps.len(), 1);

    // With all chunks in have set, nothing should be missing.
    let have: HashSet<[u8; 32]> = missing
        .iter()
        .filter_map(|cm| cm.digest.as_ref().and_then(B3Digest::to_array))
        .collect();
    let have_check = ChunkHaveCheck::Exact(have);
    let (missing2, ..) = backend.walk_cas_trees([&root], &have_check).unwrap();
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
                name: "a.txt".to_owned(),
                node: NarNode::Regular {
                    executable: false,
                    data: large_test_data(10, 2048),
                },
            },
            NarDirectoryEntry {
                name: "b.txt".to_owned(),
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
    let hex = HEXLOWER.encode(&digest);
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
    assert_eq!(ni.nar_hash, format!("sha256:{}", sha256_hex(&nar)));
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
    let path = backend.chunk_path(&HEXLOWER.encode(&digest));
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
