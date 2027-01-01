//! Narinfo metadata stored in `cas_paths`.

use std::collections::HashSet;

use ekapkgs_protocol::ekapkgs::v1::CaNode;
use prost::Message;
use rusqlite::{Connection, params};

use super::CastoreBackend;
use crate::storage::NarInfo;

impl CastoreBackend {
    /// Store narinfo metadata in SQLite for a store path.
    pub(super) fn store_metadata(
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
    pub(super) fn store_metadata_with_conn(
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
    pub(super) fn load_metadata(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        let db = self.acquire_reader();
        let mut ni = Self::load_metadata_with_conn(&db, hash)?;
        if let Some(ref mut narinfo) = ni {
            self.apply_nar_compression(narinfo, hash);
        }
        Ok(ni)
    }

    /// Load narinfo metadata using an existing connection (for use inside
    /// transactions).
    pub(super) fn load_metadata_with_conn(
        conn: &Connection,
        hash: &str,
    ) -> color_eyre::Result<Option<NarInfo>> {
        let mut stmt = conn.prepare_cached(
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

    /// Batch-load narinfo metadata for multiple hashes using SQL IN clause.
    ///
    /// Chunks the query into batches of 500 to stay within SQLite's variable
    /// limit. Returns `(available, unavailable)`.
    #[allow(clippy::type_complexity)]
    pub(super) fn batch_load_metadata(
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
