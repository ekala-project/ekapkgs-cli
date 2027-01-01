//! Bloom filters over chunk digests and store path hashes, for fast negative lookups.

use std::sync::atomic::Ordering;
use std::time::Instant;

use ekapkgs_nix::bloom::BloomFilter;

use super::CastoreBackend;

impl CastoreBackend {
    /// Build both bloom filters from the database and start using them.
    pub(super) fn rebuild_blooms(&self) {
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
    pub(super) fn path_bloom_insert(&self, hash: &str) {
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
    pub(super) fn path_bloom_maybe_contains(&self, hash: &str) -> bool {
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
