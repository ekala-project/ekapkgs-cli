//! NAR ingest: chunk staging and writing, and committing an ingest's rows.

use std::collections::HashSet;
use std::io::Write;

use data_encoding::HEXLOWER;
use ekapkgs_nix::decompose::{CHUNK_AVG, CHUNK_MAX, CHUNK_MIN};
use ekapkgs_nix::nar::NarVisitor;
use ekapkgs_protocol::ekapkgs::v1::{
    CaDirectory, CaDirectoryEntry, CaDirectoryNode, CaFileNode, CaNode, CaSymlinkNode,
};
use prost::Message;
use rusqlite::{Connection, params};

use super::db::chunk_row_exists;
use super::{CastoreBackend, FileChunkMap, INLINE_THRESHOLD};
use crate::storage::{NarInfo, pack};

impl CastoreBackend {
    /// Store a single chunk and record it in the database, returning its
    /// digest.
    ///
    /// Used for external chunk uploads, outside any other transaction.
    pub fn store_chunk(&self, data: &[u8]) -> color_eyre::Result<[u8; 32]> {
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
        let hex = HEXLOWER.encode(digest);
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
        let path = self.chunk_path(&HEXLOWER.encode(digest));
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
    pub(super) fn commit_ingest(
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
                    HEXLOWER.encode(digest)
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
}

/// A chunk written by a streaming ingest whose row is inserted at commit.
pub(super) struct NewChunk {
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
pub(super) struct IngestRows {
    /// Chunks already in this ingest, so each is staged once.
    pub(super) seen_chunks: HashSet<[u8; 32]>,
    /// Chunks the store already had; re-checked at commit.
    pub(super) existing_chunks: Vec<[u8; 32]>,
    /// Chunks written by this ingest.
    pub(super) new_chunks: Vec<NewChunk>,
    /// Each distinct file digest with its ordered `(chunk, size)` list.
    pub(super) files: FileChunkMap,
    pub(super) seen_files: HashSet<[u8; 32]>,
    /// Serialized `CaDirectory` blobs by digest.
    pub(super) directories: Vec<([u8; 32], Vec<u8>)>,
}

/// Builds the CAS tree for a NAR as `parse_nar_stream` reads it.
pub(super) struct CasIngest<'a> {
    pub(super) backend: &'a CastoreBackend,
    pub(super) rows: IngestRows,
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
                    digest: Some(file_digest.into()),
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
                    digest: Some(digest.into()),
                    size: dir_size,
                },
            )),
        })
    }
}

/// Whether two (hash, size) pairs describe the same NAR. Hashes may be in any
/// encoding nix uses; unparseable hashes never match.
pub(super) fn same_nar(a_hash: &str, a_size: u64, b_hash: &str, b_size: u64) -> bool {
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
pub(super) struct HashingReader<'a> {
    inner: &'a mut dyn std::io::Read,
    hasher: sha2::Sha256,
    len: u64,
}

impl<'a> HashingReader<'a> {
    pub(super) fn new(inner: &'a mut dyn std::io::Read) -> Self {
        use sha2::Digest;
        Self {
            inner,
            hasher: sha2::Sha256::new(),
            len: 0,
        }
    }

    /// The hex sha256 and the length.
    pub(super) fn finish(self) -> (String, u64) {
        use sha2::Digest;
        (HEXLOWER.encode(&self.hasher.finalize()), self.len)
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
