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

mod bloom;
mod db;
mod gc;
mod ingest;
mod metadata;
mod pool;
mod recovery;
mod stats;
mod tasks;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use data_encoding::HEXLOWER;
pub use db::require_current_schema;
use db::{OpenDbResult, migrate_dirs_to_db, open_db};
use ekapkgs_nix::bloom::BloomFilter;
use ekapkgs_nix::decompose::{CHUNK_MAX, chunk_rel_path};
use ekapkgs_nix::nar::{ChunkReader, parse_nar_stream, write_nar_streaming};
use ekapkgs_protocol::ekapkgs::v1::{B3Digest, CaDirectory, CaNode, ChunkMeta};
use ingest::{CasIngest, HashingReader, IngestRows, same_nar};
use pool::{DIR_CACHE_CAPACITY, DirCache, LazyReader};
use prost::Message;
use rusqlite::{Connection, params};
pub use stats::CacheStats;

use super::pack::PackStore;
use super::{NarInfo, StorageBackend};

/// A file digest and its ordered list of (chunk_digest, chunk_size) pairs.
type FileChunkMap = Vec<([u8; 32], Vec<([u8; 32], u64)>)>;

/// Combined result of a single CAS tree walk: missing chunks, directory data,
/// and file-to-chunk mappings.
type CasTreeWalkResult = (Vec<ChunkMeta>, Vec<([u8; 32], CaDirectory)>, FileChunkMap);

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
                let path = self.chunk_path(&HEXLOWER.encode(digest));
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
                                HEXLOWER.encode(digest)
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
        let exists: bool = db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM chunks WHERE digest = ?1)")?
            .query_row(params![digest.as_slice()], |row| row.get(0))?;
        Ok(exists)
    }

    /// Get the CAS root node for a store path hash.
    pub fn get_root_node(&self, hash: &str) -> color_eyre::Result<Option<CaNode>> {
        let db = self.acquire_reader();
        let mut stmt = db.prepare_cached("SELECT root_node FROM cas_paths WHERE hash = ?1")?;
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
    /// `roots` are the root nodes of the wanted paths (from `get_root_node`).
    /// `have` can be either an exact set of digests (from the flat
    /// `have_chunks` list) or a bloom filter (compact, ~1% FPR).
    pub fn walk_cas_trees<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a CaNode>,
        have: &ChunkHaveCheck,
    ) -> color_eyre::Result<CasTreeWalkResult> {
        let mut missing_chunks = Vec::new();
        let mut chunk_seen = HashSet::new();
        let mut directories = Vec::new();
        let mut dir_seen = HashSet::new();
        let mut file_mappings: FileChunkMap = Vec::new();
        let mut file_seen = HashSet::new();

        for root in roots {
            self.walk_cas_node(
                root,
                have,
                &mut chunk_seen,
                &mut missing_chunks,
                &mut dir_seen,
                &mut directories,
                &mut file_seen,
                &mut file_mappings,
            )?;
        }

        Ok((missing_chunks, directories, file_mappings))
    }

    fn chunk_path(&self, hex: &str) -> PathBuf {
        self.root.join(chunk_rel_path(hex))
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
        let data: Vec<u8> = db
            .prepare_cached("SELECT data FROM directories WHERE digest = ?1")?
            .query_row(params![digest.as_slice()], |row| row.get(0))?;
        drop(db);

        // Verify blake3 digest matches stored data to detect corruption.
        let actual = blake3::hash(&data);
        if actual.as_bytes() != digest {
            return Err(color_eyre::eyre::eyre!(
                "directory digest mismatch: expected {}, got {}",
                HEXLOWER.encode(digest),
                actual.to_hex(),
            ));
        }

        let dir = CaDirectory::decode(data.as_slice())?;

        // Insert into cache.
        if let Ok(mut cache) = self.dir_cache.lock() {
            cache.insert(*digest, dir.clone());
        }

        Ok(dir)
    }

    /// Read a file's data by reading and concatenating its chunks.
    fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>> {
        let db = self.acquire_reader();
        let mut stmt = db.prepare_cached(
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
                color_eyre::eyre::eyre!("missing chunk {}", HEXLOWER.encode(&chunk_digest))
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
                let Some(file_digest) = file.digest.as_ref().and_then(B3Digest::to_array) else {
                    return Ok(());
                };

                if file_seen.insert(file_digest) {
                    // Query file chunks once for both missing-chunk and mapping collection.
                    let db = self.acquire_reader();
                    let mut stmt = db.prepare_cached(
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
                                digest: Some(chunk_digest.into()),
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
                let Some(dir_digest) = dir.digest.as_ref().and_then(B3Digest::to_array) else {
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
}

impl StorageBackend for CastoreBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> &'static str {
        "castore"
    }

    fn has_narinfo(&self, hash: &str) -> color_eyre::Result<bool> {
        // Fast path: bloom filter says definitely not present.
        if !self.path_bloom_maybe_contains(hash) {
            return Ok(false);
        }
        let db = self.acquire_reader();
        let exists: bool = db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM cas_paths WHERE hash = ?1)")?
            .query_row(params![hash], |row| row.get(0))?;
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

    fn get_nar(&self, file_path: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        // Size the buffer up front: growing it by doubling briefly holds up
        // to three times the NAR. Compressed output is smaller than
        // `nar_size`, so only reserve for uncompressed NARs.
        let hash = super::nar_file_hash(file_path);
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
        let hash = super::nar_file_hash(file_path);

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
        let hash = super::nar_file_hash(file_path);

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
        let mut stmt = db.prepare_cached(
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
                color_eyre::eyre::eyre!("missing chunk {}", HEXLOWER.encode(chunk_digest))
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
