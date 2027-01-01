//! Garbage collection support: access tracking, totals and path eviction.

use std::collections::HashSet;

use data_encoding::HEXLOWER;
use ekapkgs_protocol::ekapkgs::v1::{B3Digest, CaDirectory, CaNode};
use prost::Message;
use rusqlite::{Connection, params};

use super::CastoreBackend;

impl CastoreBackend {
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
            let mut stmt =
                tx.prepare_cached("SELECT file_digest FROM path_files WHERE path_hash = ?1")?;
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
        {
            let mut file_referenced = tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM path_files WHERE file_digest = ?1)")?;
            let mut file_chunks =
                tx.prepare_cached("SELECT chunk_digest FROM file_chunks WHERE file_digest = ?1")?;
            let mut delete_file_chunks =
                tx.prepare_cached("DELETE FROM file_chunks WHERE file_digest = ?1")?;
            for file_digest in &file_digests {
                let still_referenced: bool =
                    file_referenced.query_row(params![file_digest.as_slice()], |row| row.get(0))?;

                if !still_referenced {
                    let chunks: Vec<Vec<u8>> = file_chunks
                        .query_map(params![file_digest.as_slice()], |row| row.get(0))?
                        .filter_map(std::result::Result::ok)
                        .collect();

                    for chunk_vec in chunks {
                        if let Ok(d) = <[u8; 32]>::try_from(chunk_vec.as_slice()) {
                            chunk_digests_to_check.insert(d);
                        }
                    }

                    delete_file_chunks.execute(params![file_digest.as_slice()])?;
                }
            }
        }

        // 4. For each chunk, check if it's still referenced by any remaining file_chunks row. If
        //    not, delete its row, and its file once the transaction has committed.
        let mut bytes_freed: u64 = 0;
        let mut unlink = Vec::new();
        {
            let mut chunk_referenced = tx.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM file_chunks WHERE chunk_digest = ?1)",
            )?;
            let mut chunk_size = tx.prepare_cached("SELECT size FROM chunks WHERE digest = ?1")?;
            let mut delete_chunk = tx.prepare_cached("DELETE FROM chunks WHERE digest = ?1")?;
            for chunk_digest in &chunk_digests_to_check {
                let still_referenced: bool = chunk_referenced
                    .query_row(params![chunk_digest.as_slice()], |row| row.get(0))?;

                if !still_referenced {
                    let size: Option<i64> = chunk_size
                        .query_row(params![chunk_digest.as_slice()], |row| row.get(0))
                        .ok();

                    delete_chunk.execute(params![chunk_digest.as_slice()])?;

                    if let Some(size) = size {
                        bytes_freed += size as u64;
                    }

                    unlink.push(self.chunk_path(&HEXLOWER.encode(chunk_digest)));
                }
            }
        }

        tx.commit()?;
        // Only now are the rows gone: unlinking before the commit would leave
        // rows pointing at missing files if the commit failed.
        for path in unlink {
            let _ = std::fs::remove_file(path);
        }
        self.invalidate_stats_cache();
        Ok(bytes_freed)
    }

    /// Walk a CaNode tree recursively, collecting all file digests.
    /// Uses the DB connection to load directory contents.
    pub(super) fn collect_file_digests_from_tree(
        conn: &Connection,
        ca_node: &CaNode,
        file_digests: &mut HashSet<[u8; 32]>,
    ) {
        let Some(node) = ca_node.node.as_ref() else {
            return;
        };

        match node {
            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::File(file) => {
                if let Some(d) = file.digest.as_ref().and_then(B3Digest::to_array) {
                    file_digests.insert(d);
                }
            },

            ekapkgs_protocol::ekapkgs::v1::ca_node::Node::Directory(dir) => {
                if let Some(digest) = &dir.digest {
                    if let Some(d) = digest.to_array() {
                        // Load directory data from SQLite and recurse.
                        let data: Option<Vec<u8>> = conn
                            .prepare_cached("SELECT data FROM directories WHERE digest = ?1")
                            .and_then(|mut stmt| {
                                stmt.query_row(params![d.as_slice()], |row| row.get(0))
                            })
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
}
