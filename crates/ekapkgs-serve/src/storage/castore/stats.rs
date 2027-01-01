//! Aggregate storage statistics and memory accounting.

use std::sync::atomic::Ordering;
use std::time::Instant;

use ekapkgs_protocol::ekapkgs::v1::MemoryComponent;
use prost::Message;

use super::CastoreBackend;
use super::db::{READER_CACHE_BYTES, WRITER_CACHE_BYTES, page_cache_limit};
use crate::storage::pack::PackStore;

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

impl CastoreBackend {
    /// Compute all aggregate storage stats in a single DB round trip.
    pub(super) fn compute_stats(&self) -> color_eyre::Result<CacheStats> {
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
}
