//! Client-side content-addressed chunk store.
//!
//! Mirrors the server's castore backend layout. Persists downloaded chunks
//! and metadata so that future pulls can negotiate at the chunk level,
//! transferring only the data that actually changed between package versions.
//!
//! On-disk layout:
//!   ~/.cache/ekapkgs/castore/
//!     castore.db                         — SQLite metadata
//!     chunks/{hex[0..4]}/{hex}.chunk     — blob chunks

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use data_encoding::HEXLOWER;
use ekapkgs_nix::nar::ChunkReader;
use ekapkgs_protocol::ekapkgs::v1::ca_node::Node;
use ekapkgs_protocol::ekapkgs::v1::{B3Digest, CaDirectory, CaNode, ChunkNegotiateResponse};
use prost::Message;
use rusqlite::{Connection, params};

/// Return the default path for the client chunk store.
fn default_store_path() -> PathBuf {
    crate::dirs::cache_dir().join("castore")
}

pub struct ChunkStore {
    root: PathBuf,
    db: Mutex<Connection>,
}

impl ChunkStore {
    /// Open or create a chunk store at the given root directory.
    pub fn open_at(root: PathBuf) -> color_eyre::Result<Self> {
        std::fs::create_dir_all(root.join("chunks"))?;

        let db_path = root.join("castore.db");
        let conn = open_db(&db_path)?;
        create_tables(&conn)?;

        Ok(Self {
            root,
            db: Mutex::new(conn),
        })
    }

    /// Open or create the chunk store at the default cache location.
    pub fn open() -> color_eyre::Result<Self> {
        Self::open_at(default_store_path())
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Return all known chunk digests for the `have_chunks` negotiation field.
    pub fn all_chunk_digests(&self) -> color_eyre::Result<Vec<[u8; 32]>> {
        let db = self.db();
        let mut stmt = db.prepare_cached("SELECT digest FROM chunks")?;
        let digests = stmt
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .filter_map(|r| <[u8; 32]>::try_from(r.ok()?.as_slice()).ok())
            .collect();
        Ok(digests)
    }

    /// Store a chunk on disk and record it in the database.
    #[cfg(test)]
    pub fn store_chunk(&self, digest: &[u8; 32], data: &[u8]) -> color_eyre::Result<()> {
        self.write_chunk_file(digest, data)?;
        self.record_chunks(&[(*digest, data.len() as u64)])
    }

    /// Write a chunk's file, atomically: it is written to a temporary file
    /// in the same directory and renamed into place, so an interrupted
    /// write never leaves a torn chunk behind.
    ///
    /// Call [`record_chunks`](Self::record_chunks) afterwards so the chunk
    /// is offered in negotiation.
    pub fn write_chunk_file(&self, digest: &[u8; 32], data: &[u8]) -> color_eyre::Result<()> {
        let path = self.chunk_path(digest);
        if path.exists() {
            return Ok(());
        }
        let parent = path
            .parent()
            .ok_or_else(|| color_eyre::eyre::eyre!("chunk path has no parent"))?;
        std::fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(data)?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Record chunks whose files have been written, in one transaction.
    pub fn record_chunks(&self, chunks: &[([u8; 32], u64)]) -> color_eyre::Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT OR IGNORE INTO chunks (digest, size) VALUES (?1, ?2)")?;
            for (digest, size) in chunks {
                stmt.execute(params![digest.as_slice(), *size as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Read a chunk by its blake3 digest.
    pub fn get_chunk(&self, digest: &[u8; 32]) -> color_eyre::Result<Option<Vec<u8>>> {
        match std::fs::read(self.chunk_path(digest)) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Store a serialized CaDirectory in the database.
    #[cfg(test)]
    pub fn store_directory(&self, digest: &[u8; 32], data: &[u8]) -> color_eyre::Result<()> {
        let db = self.db();
        insert_directory(&db, digest, data)
    }

    /// Load and decode a CaDirectory from the database.
    pub fn load_directory(&self, digest: &[u8; 32]) -> color_eyre::Result<CaDirectory> {
        let db = self.db();
        let data: Vec<u8> = db
            .prepare_cached("SELECT data FROM directories WHERE digest = ?1")?
            .query_row(params![digest.as_slice()], |row| row.get(0))?;
        Ok(CaDirectory::decode(data.as_slice())?)
    }

    /// Store file-to-chunk mappings in the database.
    #[cfg(test)]
    pub fn store_file_chunks(
        &self,
        file_digest: &[u8; 32],
        chunks: &[([u8; 32], u64)],
    ) -> color_eyre::Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        insert_file_chunks(&tx, file_digest, chunks)?;
        tx.commit()?;
        Ok(())
    }

    /// Read a file's data by concatenating its chunks in order.
    pub fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>> {
        let chunks: Vec<Vec<u8>> = {
            let db = self.db();
            let mut stmt = db.prepare_cached(
                "SELECT chunk_digest FROM file_chunks WHERE file_digest = ?1 ORDER BY chunk_index",
            )?;
            stmt.query_map(params![file_digest.as_slice()], |row| row.get(0))?
                .collect::<Result<_, _>>()?
        };

        let mut data = Vec::new();
        for chunk_digest_vec in chunks {
            let chunk_digest: [u8; 32] = chunk_digest_vec
                .as_slice()
                .try_into()
                .map_err(|_| color_eyre::eyre::eyre!("invalid chunk digest length"))?;
            let chunk_data = self.get_chunk(&chunk_digest)?.ok_or_else(|| {
                color_eyre::eyre::eyre!("missing chunk {}", HEXLOWER.encode(&chunk_digest))
            })?;
            data.extend_from_slice(&chunk_data);
        }

        Ok(data)
    }

    /// Index all directory and file-chunk metadata from a `ChunkNegotiateResponse`.
    ///
    /// Call this after receiving the negotiate response and before downloading
    /// chunks, so that directory/file metadata is available for NAR reassembly.
    pub fn index_response(&self, response: &ChunkNegotiateResponse) -> color_eyre::Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;

        for dir_data in &response.directories {
            let Some(digest) = dir_data.digest.as_ref().and_then(B3Digest::to_array) else {
                continue;
            };
            if let Some(dir) = &dir_data.directory {
                insert_directory(&tx, &digest, &dir.encode_to_vec())?;
            }
        }

        for mapping in &response.file_chunk_mappings {
            let Some(file_digest) = mapping.file_digest.as_ref().and_then(B3Digest::to_array)
            else {
                continue;
            };
            let chunks: Vec<([u8; 32], u64)> = mapping
                .chunks
                .iter()
                .filter_map(|cm| Some((cm.digest.as_ref()?.to_array()?, cm.size)))
                .collect();
            insert_file_chunks(&tx, &file_digest, &chunks)?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Record CAS path mappings so their chunks are included in future
    /// `have_chunks` negotiation requests, in one transaction. Re-recording
    /// a path marks it as recently used for eviction.
    pub fn record_cas_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = (&'a str, &'a CaNode)>,
    ) -> color_eyre::Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut db = self.db();
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO cas_paths (hash, root_node, added_at) VALUES (?1, ?2, ?3)",
            )?;
            for (hash, root_node) in paths {
                stmt.execute(params![hash, root_node.encode_to_vec(), now as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Return total bytes stored in chunks.
    pub fn total_chunk_bytes(&self) -> color_eyre::Result<u64> {
        let db = self.db();
        let total: i64 = db.query_row("SELECT COALESCE(SUM(size), 0) FROM chunks", [], |row| {
            row.get(0)
        })?;
        Ok(total as u64)
    }

    /// Evict least recently used CAS paths until the chunks still needed by
    /// the remaining paths total at most `target_bytes`, then delete every
    /// chunk, file mapping and directory no remaining path references.
    /// Returns the number of chunk bytes freed.
    pub fn evict_to_size(&self, target_bytes: u64) -> color_eyre::Result<u64> {
        if self.total_chunk_bytes()? <= target_bytes {
            return Ok(0);
        }

        let mut db = self.db();

        let chunk_sizes: HashMap<Vec<u8>, u64> = db
            .prepare("SELECT digest, size FROM chunks")?
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u64)))?
            .collect::<Result<_, _>>()?;

        // Newest first: keep paths while their chunks fit under the target.
        let paths: Vec<(String, Vec<u8>)> = db
            .prepare("SELECT hash, root_node FROM cas_paths ORDER BY added_at DESC, hash")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;

        let mut kept = Reachable::default();
        let mut kept_chunks: HashSet<Vec<u8>> = HashSet::new();
        let mut kept_bytes = 0u64;
        let mut evict: Vec<String> = Vec::new();
        for (hash, root_bytes) in paths {
            if !evict.is_empty() {
                evict.push(hash);
                continue;
            }
            let mut reach = Reachable::default();
            if let Ok(root) = CaNode::decode(root_bytes.as_slice()) {
                reach.walk(&root, &db)?;
            }
            let chunks = file_chunk_digests(&db, &reach.files)?;
            let added: u64 = chunks
                .iter()
                .filter(|c| !kept_chunks.contains(*c))
                .filter_map(|c| chunk_sizes.get(c))
                .sum();
            if kept_bytes + added > target_bytes {
                evict.push(hash);
                continue;
            }
            kept_bytes += added;
            kept_chunks.extend(chunks);
            kept.files.extend(reach.files);
            kept.dirs.extend(reach.dirs);
        }

        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM cas_paths WHERE hash = ?1")?;
            for hash in &evict {
                stmt.execute(params![hash])?;
            }
        }
        delete_unreferenced(&tx, "file_chunks", "file_digest", &kept.files)?;
        delete_unreferenced(&tx, "directories", "digest", &kept.dirs)?;

        let orphans: Vec<(Vec<u8>, i64)> = tx
            .prepare(
                "SELECT digest, size FROM chunks WHERE NOT EXISTS (SELECT 1 FROM file_chunks \
                 WHERE file_chunks.chunk_digest = chunks.digest)",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut freed = 0u64;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM chunks WHERE digest = ?1")?;
            for (digest, size) in &orphans {
                stmt.execute(params![digest])?;
                freed += *size as u64;
            }
        }
        tx.commit()?;
        drop(db);

        for (digest, _) in &orphans {
            if let Ok(d) = <[u8; 32]>::try_from(digest.as_slice()) {
                let _ = std::fs::remove_file(self.chunk_path(&d));
            }
        }

        Ok(freed)
    }

    fn chunk_path(&self, digest: &[u8; 32]) -> PathBuf {
        self.root.join(ekapkgs_nix::decompose::chunk_rel_path(
            &HEXLOWER.encode(digest),
        ))
    }
}

impl ChunkReader for ChunkStore {
    fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>> {
        self.read_file_data(file_digest)
    }

    fn load_directory(
        &self,
        digest: &[u8; 32],
    ) -> color_eyre::Result<ekapkgs_protocol::ekapkgs::v1::CaDirectory> {
        self.load_directory(digest)
    }
}

// --- Database helpers ---

fn open_db(path: &Path) -> color_eyre::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA \
         busy_timeout=5000;",
    )?;
    Ok(conn)
}

fn create_tables(conn: &Connection) -> color_eyre::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS chunks (
            digest       BLOB PRIMARY KEY,
            size         INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS file_chunks (
            file_digest  BLOB NOT NULL,
            chunk_index  INTEGER NOT NULL,
            chunk_digest BLOB NOT NULL,
            chunk_size   INTEGER NOT NULL,
            PRIMARY KEY (file_digest, chunk_index)
        );
        CREATE TABLE IF NOT EXISTS directories (
            digest       BLOB PRIMARY KEY,
            data         BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS cas_paths (
            hash         TEXT PRIMARY KEY,
            root_node    BLOB NOT NULL,
            added_at     INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_file_chunks_digest ON file_chunks(chunk_digest);",
    )?;
    Ok(())
}

fn insert_directory(conn: &Connection, digest: &[u8; 32], data: &[u8]) -> color_eyre::Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO directories (digest, data) VALUES (?1, ?2)")?
        .execute(params![digest.as_slice(), data])?;
    Ok(())
}

fn insert_file_chunks(
    conn: &Connection,
    file_digest: &[u8; 32],
    chunks: &[([u8; 32], u64)],
) -> color_eyre::Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO file_chunks (file_digest, chunk_index, chunk_digest, chunk_size) \
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (i, (chunk_digest, chunk_size)) in chunks.iter().enumerate() {
        stmt.execute(params![
            file_digest.as_slice(),
            i as i64,
            chunk_digest.as_slice(),
            *chunk_size as i64,
        ])?;
    }
    Ok(())
}

/// The chunk digests of `files`.
fn file_chunk_digests(
    conn: &Connection,
    files: &HashSet<[u8; 32]>,
) -> color_eyre::Result<HashSet<Vec<u8>>> {
    let mut stmt =
        conn.prepare_cached("SELECT chunk_digest FROM file_chunks WHERE file_digest = ?1")?;
    let mut out = HashSet::new();
    for file in files {
        for digest in stmt.query_map(params![file.as_slice()], |row| row.get(0))? {
            out.insert(digest?);
        }
    }
    Ok(out)
}

/// Delete the rows of `table` whose `column` digest is not in `keep`.
fn delete_unreferenced(
    conn: &Connection,
    table: &str,
    column: &str,
    keep: &HashSet<[u8; 32]>,
) -> color_eyre::Result<()> {
    let present: Vec<Vec<u8>> = conn
        .prepare(&format!("SELECT DISTINCT {column} FROM {table}"))?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare(&format!("DELETE FROM {table} WHERE {column} = ?1"))?;
    for digest in present {
        let kept = <[u8; 32]>::try_from(digest.as_slice()).is_ok_and(|d| keep.contains(&d));
        if !kept {
            stmt.execute(params![digest])?;
        }
    }
    Ok(())
}

/// The file and directory digests reachable from CaNode roots.
#[derive(Default)]
struct Reachable {
    files: HashSet<[u8; 32]>,
    dirs: HashSet<[u8; 32]>,
}

impl Reachable {
    /// Add everything reachable from `ca_node`, reading directories from
    /// the database. Directories that are missing or undecodable are
    /// treated as empty.
    fn walk(&mut self, ca_node: &CaNode, db: &Connection) -> color_eyre::Result<()> {
        match ca_node.node.as_ref() {
            Some(Node::File(file)) => {
                if let Some(d) = file.digest.as_ref().and_then(B3Digest::to_array) {
                    self.files.insert(d);
                }
            },
            Some(Node::Directory(dir)) => {
                let Some(d) = dir.digest.as_ref().and_then(B3Digest::to_array) else {
                    return Ok(());
                };
                if !self.dirs.insert(d) {
                    return Ok(());
                }
                let data: Option<Vec<u8>> = db
                    .prepare_cached("SELECT data FROM directories WHERE digest = ?1")?
                    .query_row(params![d.as_slice()], |row| row.get(0))
                    .ok();
                if let Some(ca_dir) =
                    data.and_then(|data| CaDirectory::decode(data.as_slice()).ok())
                {
                    for child in ca_dir.entries.iter().filter_map(|e| e.node.as_ref()) {
                        self.walk(child, db)?;
                    }
                }
            },
            Some(Node::Symlink(_)) | None => {},
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ekapkgs_nix::nar::{NarDirectoryEntry, NarNode, write_nar_streaming};
    use ekapkgs_protocol::ekapkgs::v1::{
        CaDirectoryEntry, CaDirectoryNode, CaFileNode, CaSymlinkNode,
    };

    use super::*;

    fn setup() -> (tempfile::TempDir, ChunkStore) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = ChunkStore::open_at(dir.path().to_path_buf()).unwrap();
        (dir, store)
    }

    /// Reassemble `root` into a NAR and parse it back.
    fn reassemble(store: &ChunkStore, root: &CaNode) -> NarNode {
        let mut nar = Vec::new();
        write_nar_streaming(&mut nar, root, store).unwrap();
        ekapkgs_nix::nar::parse_nar(&nar).unwrap()
    }

    fn file_node(digest: [u8; 32], size: u64, executable: bool) -> CaNode {
        CaNode {
            node: Some(Node::File(CaFileNode {
                digest: Some(B3Digest::from(digest)),
                size,
                executable,
            })),
        }
    }

    #[test]
    fn open_creates_db_and_dirs() {
        let dir = tempfile::TempDir::new().unwrap();
        ChunkStore::open_at(dir.path().to_path_buf()).unwrap();
        assert!(dir.path().join("castore.db").exists());
        assert!(dir.path().join("chunks").is_dir());
    }

    #[test]
    fn store_and_get_chunk() {
        let (dir, store) = setup();
        let data = b"hello chunk data";
        let digest = *blake3::hash(data).as_bytes();

        store.store_chunk(&digest, data).unwrap();
        let retrieved = store.get_chunk(&digest).unwrap().unwrap();
        assert_eq!(retrieved, data);

        // Stored at the shared layout, with no temporary files left over.
        let hex = HEXLOWER.encode(&digest);
        let path = dir.path().join(format!("chunks/{}/{hex}.chunk", &hex[..4]));
        assert!(path.exists());
        let siblings = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(siblings, 1);
    }

    #[test]
    fn get_missing_chunk_returns_none() {
        let (_dir, store) = setup();
        let missing = [0u8; 32];
        assert!(store.get_chunk(&missing).unwrap().is_none());
    }

    #[test]
    fn all_chunk_digests() {
        let (_dir, store) = setup();

        let d1 = b"chunk one";
        let d2 = b"chunk two";
        let h1 = *blake3::hash(d1).as_bytes();
        let h2 = *blake3::hash(d2).as_bytes();

        store.store_chunk(&h1, d1).unwrap();
        store.store_chunk(&h2, d2).unwrap();

        let digests = store.all_chunk_digests().unwrap();
        assert_eq!(digests.len(), 2);
        assert!(digests.contains(&h1));
        assert!(digests.contains(&h2));
    }

    #[test]
    fn store_and_load_directory() {
        let (_dir, store) = setup();

        let ca_dir = CaDirectory {
            entries: vec![CaDirectoryEntry {
                name: "hello.txt".to_owned(),
                node: Some(CaNode {
                    node: Some(Node::Symlink(CaSymlinkNode {
                        target: "/tmp".to_owned(),
                    })),
                }),
            }],
        };

        let encoded = ca_dir.encode_to_vec();
        let digest = *blake3::hash(&encoded).as_bytes();

        store.store_directory(&digest, &encoded).unwrap();
        let loaded = store.load_directory(&digest).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].name, "hello.txt");
    }

    #[test]
    fn file_chunks_roundtrip() {
        let (_dir, store) = setup();

        let chunk1 = b"first chunk data";
        let chunk2 = b"second chunk data";
        let h1 = *blake3::hash(chunk1).as_bytes();
        let h2 = *blake3::hash(chunk2).as_bytes();

        store.store_chunk(&h1, chunk1).unwrap();
        store.store_chunk(&h2, chunk2).unwrap();

        let file_data = [chunk1.as_slice(), chunk2.as_slice()].concat();
        let file_digest = *blake3::hash(&file_data).as_bytes();

        store
            .store_file_chunks(
                &file_digest,
                &[(h1, chunk1.len() as u64), (h2, chunk2.len() as u64)],
            )
            .unwrap();

        let reconstructed = store.read_file_data(&file_digest).unwrap();
        assert_eq!(reconstructed, file_data);
    }

    #[test]
    fn reconstruct_symlink() {
        let (_dir, store) = setup();

        let ca_node = CaNode {
            node: Some(Node::Symlink(CaSymlinkNode {
                target: "/nix/store/abc123".to_owned(),
            })),
        };

        assert_eq!(
            reassemble(&store, &ca_node),
            NarNode::Symlink {
                target: "/nix/store/abc123".to_owned(),
            }
        );
    }

    #[test]
    fn reconstruct_regular_file() {
        let (_dir, store) = setup();

        let file_content = b"hello world file content";
        let chunk_digest = *blake3::hash(file_content).as_bytes();
        let file_digest = chunk_digest; // single chunk = same digest

        store.store_chunk(&chunk_digest, file_content).unwrap();
        store
            .store_file_chunks(&file_digest, &[(chunk_digest, file_content.len() as u64)])
            .unwrap();

        let ca_node = file_node(file_digest, file_content.len() as u64, true);
        assert_eq!(
            reassemble(&store, &ca_node),
            NarNode::Regular {
                executable: true,
                data: file_content.to_vec(),
            }
        );
    }

    #[test]
    fn reconstruct_directory() {
        let (_dir, store) = setup();

        // Store file chunks.
        let file_data = b"test file";
        let chunk_digest = *blake3::hash(file_data).as_bytes();
        let file_digest = chunk_digest;
        store.store_chunk(&chunk_digest, file_data).unwrap();
        store
            .store_file_chunks(&file_digest, &[(chunk_digest, file_data.len() as u64)])
            .unwrap();

        // Build and store directory.
        let ca_dir = CaDirectory {
            entries: vec![
                CaDirectoryEntry {
                    name: "data.txt".to_owned(),
                    node: Some(file_node(file_digest, file_data.len() as u64, false)),
                },
                CaDirectoryEntry {
                    name: "link".to_owned(),
                    node: Some(CaNode {
                        node: Some(Node::Symlink(CaSymlinkNode {
                            target: "data.txt".to_owned(),
                        })),
                    }),
                },
            ],
        };

        let dir_encoded = ca_dir.encode_to_vec();
        let dir_digest = *blake3::hash(&dir_encoded).as_bytes();
        store.store_directory(&dir_digest, &dir_encoded).unwrap();

        // Build root CaNode.
        let root = CaNode {
            node: Some(Node::Directory(CaDirectoryNode {
                digest: Some(B3Digest::from(dir_digest)),
                size: 2,
            })),
        };

        let expected = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "data.txt".to_owned(),
                    node: NarNode::Regular {
                        executable: false,
                        data: file_data.to_vec(),
                    },
                },
                NarDirectoryEntry {
                    name: "link".to_owned(),
                    node: NarNode::Symlink {
                        target: "data.txt".to_owned(),
                    },
                },
            ],
        };
        assert_eq!(reassemble(&store, &root), expected);
    }

    #[test]
    fn record_and_recall_cas_path() {
        let (dir, store) = setup();

        let root = CaNode {
            node: Some(Node::Symlink(CaSymlinkNode {
                target: "/test".to_owned(),
            })),
        };

        store.record_cas_paths([("abc123", &root)]).unwrap();

        // Reopen the store and verify the path persists.
        drop(store);
        let store2 = ChunkStore::open_at(dir.path().to_path_buf()).unwrap();
        let db = store2.db();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM cas_paths WHERE hash = 'abc123'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn chunk_deduplication() {
        let (_dir, store) = setup();
        let data = b"shared chunk content";
        let digest = *blake3::hash(data).as_bytes();

        // Store twice — should only create one file.
        store.store_chunk(&digest, data).unwrap();
        store.store_chunk(&digest, data).unwrap();

        let digests = store.all_chunk_digests().unwrap();
        assert_eq!(digests.len(), 1);
    }

    /// Store a single-file CAS path made of `chunks` (each 100 bytes, filled
    /// with the given byte) and record it with `added_at`.
    fn add_path(store: &ChunkStore, hash: &str, chunks: &[u8], added_at: i64) -> CaNode {
        let mut metas = Vec::new();
        for &c in chunks {
            let data = vec![c; 100];
            let digest = *blake3::hash(&data).as_bytes();
            store.store_chunk(&digest, &data).unwrap();
            metas.push((digest, 100));
        }
        let file_digest = *blake3::hash(hash.as_bytes()).as_bytes();
        store.store_file_chunks(&file_digest, &metas).unwrap();
        let root = file_node(file_digest, 100 * chunks.len() as u64, false);
        store.record_cas_paths([(hash, &root)]).unwrap();
        store
            .db()
            .execute(
                "UPDATE cas_paths SET added_at = ?1 WHERE hash = ?2",
                params![added_at, hash],
            )
            .unwrap();
        root
    }

    fn cas_path_hashes(store: &ChunkStore) -> Vec<String> {
        let db = store.db();
        let mut stmt = db
            .prepare("SELECT hash FROM cas_paths ORDER BY hash")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn evict_under_target_is_a_no_op() {
        let (_dir, store) = setup();
        add_path(&store, "a", &[1, 2], 1);
        assert_eq!(store.evict_to_size(1000).unwrap(), 0);
        assert_eq!(cas_path_hashes(&store), ["a"]);
        assert_eq!(store.total_chunk_bytes().unwrap(), 200);
    }

    #[test]
    fn evict_removes_oldest_paths_and_their_chunks() {
        let (dir, store) = setup();
        add_path(&store, "old", &[1, 2], 1);
        add_path(&store, "mid", &[3], 2);
        let new = add_path(&store, "new", &[4, 5], 3);
        assert_eq!(store.total_chunk_bytes().unwrap(), 500);

        // Room for "new" and "mid" (300 bytes), not "old".
        let freed = store.evict_to_size(300).unwrap();
        assert_eq!(freed, 200);
        assert_eq!(cas_path_hashes(&store), ["mid", "new"]);
        assert_eq!(store.total_chunk_bytes().unwrap(), 300);

        // The evicted path's chunk files are gone; kept paths still reassemble.
        let gone = *blake3::hash(&[1u8; 100]).as_bytes();
        assert!(store.get_chunk(&gone).unwrap().is_none());
        let hex = HEXLOWER.encode(&gone);
        assert!(
            !dir.path()
                .join(format!("chunks/{}/{hex}.chunk", &hex[..4]))
                .exists()
        );
        let file_chunk_rows: i64 = store
            .db()
            .query_row("SELECT COUNT(*) FROM file_chunks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(file_chunk_rows, 3);
        assert_eq!(
            reassemble(&store, &new),
            NarNode::Regular {
                executable: false,
                data: [vec![4u8; 100], vec![5u8; 100]].concat(),
            }
        );
    }

    #[test]
    fn evict_keeps_chunks_shared_with_remaining_paths() {
        let (_dir, store) = setup();
        // "old" and "new" share chunk 2.
        add_path(&store, "old", &[1, 2], 1);
        add_path(&store, "new", &[2, 3], 2);
        assert_eq!(store.total_chunk_bytes().unwrap(), 300);

        let freed = store.evict_to_size(250).unwrap();
        assert_eq!(freed, 100);
        assert_eq!(cas_path_hashes(&store), ["new"]);
        let shared = *blake3::hash(&[2u8; 100]).as_bytes();
        assert!(store.get_chunk(&shared).unwrap().is_some());
        assert_eq!(store.total_chunk_bytes().unwrap(), 200);
    }

    #[test]
    fn evict_frees_orphaned_chunks_first() {
        let (_dir, store) = setup();
        add_path(&store, "a", &[1], 1);
        // A chunk no path references, e.g. from an interrupted pull.
        let data = vec![9u8; 100];
        store
            .store_chunk(blake3::hash(&data).as_bytes(), &data)
            .unwrap();

        let freed = store.evict_to_size(150).unwrap();
        assert_eq!(freed, 100);
        assert_eq!(cas_path_hashes(&store), ["a"]);
    }
}
