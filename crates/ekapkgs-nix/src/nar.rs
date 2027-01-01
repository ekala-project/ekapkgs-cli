//! Minimal NAR (Nix Archive) format parser and writer.
//!
//! The NAR format is:
//!   str("nix-archive-1") nar-obj
//!
//! Where str(s) = int(|s|) + pad(s), int(n) = 64-bit LE, and pad(s) = s
//! padded with null bytes to a multiple of 8.
//!
//! A nar-obj is: str("(") str("type") str(<type>) <content> str(")")
//!
//! Types:
//!   "regular"   — optional str("executable") str("") then str("contents") str(data)
//!   "directory"  — zero or more entries, each:
//!       str("entry") str("(") str("name") str(name) str("node") <nar-obj> str(")")
//!       entries MUST be sorted by name
//!   "symlink"   — str("target") str(target)

use color_eyre::eyre::{bail, ensure};

/// A parsed NAR tree node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarNode {
    Regular { executable: bool, data: Vec<u8> },
    Directory { entries: Vec<NarDirectoryEntry> },
    Symlink { target: String },
}

/// A single entry within a NAR directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarDirectoryEntry {
    pub name: String,
    pub node: NarNode,
}

// --- Parsing ---

/// Parse a NAR archive from bytes into a `NarNode` tree.
///
/// Holds every file's contents in memory; use [`parse_nar_stream`] with
/// a [`NarVisitor`] for large NARs. Bytes after the root object are
/// ignored.
pub fn parse_nar(mut data: &[u8]) -> color_eyre::Result<NarNode> {
    parse_nar_stream(&mut data, &mut TreeBuilder)
}

/// A [`NarVisitor`] that builds a [`NarNode`] tree, reading file contents
/// into memory.
#[derive(Debug, Default, Clone, Copy)]
pub struct TreeBuilder;

impl NarVisitor for TreeBuilder {
    type Node = NarNode;

    fn regular(
        &mut self,
        executable: bool,
        len: u64,
        contents: &mut dyn std::io::Read,
    ) -> color_eyre::Result<NarNode> {
        // `len` comes from the NAR; cap the up-front allocation.
        let mut data = Vec::with_capacity(usize::try_from(len).unwrap_or(0).min(1 << 20));
        contents.read_to_end(&mut data)?;
        Ok(NarNode::Regular { executable, data })
    }

    fn symlink(&mut self, target: String) -> color_eyre::Result<NarNode> {
        Ok(NarNode::Symlink { target })
    }

    fn directory(&mut self, entries: Vec<(String, NarNode)>) -> color_eyre::Result<NarNode> {
        Ok(NarNode::Directory {
            entries: entries
                .into_iter()
                .map(|(name, node)| NarDirectoryEntry { name, node })
                .collect(),
        })
    }
}

// --- Streaming parsing ---

/// Longest string accepted for NAR tokens, entry names and symlink targets
/// by [`parse_nar_stream`]. File contents are streamed and not limited.
const MAX_NAR_STRING: u64 = 64 * 1024;

/// Deepest directory nesting accepted by [`parse_nar_stream`], so a hostile
/// NAR can't overflow the stack.
const MAX_NAR_DEPTH: usize = 256;

/// Callbacks for [`parse_nar_stream`], which builds a tree of `Self::Node`
/// bottom-up without holding file contents in memory.
pub trait NarVisitor {
    type Node;

    /// A regular file of `len` bytes. `contents` yields exactly those bytes;
    /// anything the visitor doesn't read is skipped.
    fn regular(
        &mut self,
        executable: bool,
        len: u64,
        contents: &mut dyn std::io::Read,
    ) -> color_eyre::Result<Self::Node>;

    /// A symlink.
    fn symlink(&mut self, target: String) -> color_eyre::Result<Self::Node>;

    /// A directory, called after all of its entries, in NAR order.
    fn directory(&mut self, entries: Vec<(String, Self::Node)>) -> color_eyre::Result<Self::Node>;
}

/// Parse a NAR from `reader`, calling `visitor` for each node, and return
/// the root node. Bytes after the root object are left unread.
///
/// Only one file's chunk of contents is in flight at a time, so memory use
/// doesn't depend on the NAR's size. Rejects entry names that are empty,
/// `.`, `..`, or contain `/` or NUL.
pub fn parse_nar_stream<R: std::io::Read, V: NarVisitor>(
    reader: &mut R,
    visitor: &mut V,
) -> color_eyre::Result<V::Node> {
    let mut r = StreamReader { inner: reader };
    r.expect_str("nix-archive-1")?;
    stream_obj(&mut r, visitor, 0)
}

struct StreamReader<'r, R> {
    inner: &'r mut R,
}

impl<R: std::io::Read> StreamReader<'_, R> {
    fn read_u64(&mut self) -> color_eyre::Result<u64> {
        let mut buf = [0u8; 8];
        self.inner
            .read_exact(&mut buf)
            .map_err(|e| color_eyre::eyre::eyre!("unexpected end of NAR: {e}"))?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Skip the zero padding after a string of `len` bytes.
    fn skip_padding(&mut self, len: u64) -> color_eyre::Result<()> {
        let pad = ((8 - (len % 8)) % 8) as usize;
        let mut buf = [0u8; 8];
        self.inner
            .read_exact(&mut buf[..pad])
            .map_err(|e| color_eyre::eyre::eyre!("unexpected end of NAR: {e}"))?;
        ensure!(buf[..pad].iter().all(|&b| b == 0), "non-zero NAR padding");
        Ok(())
    }

    /// Read a short string (token, name or symlink target).
    fn read_bytes(&mut self) -> color_eyre::Result<Vec<u8>> {
        let len = self.read_u64()?;
        ensure!(
            len <= MAX_NAR_STRING,
            "NAR string of {len} bytes exceeds the {MAX_NAR_STRING}-byte limit"
        );
        let mut buf = vec![0u8; len as usize];
        self.inner
            .read_exact(&mut buf)
            .map_err(|e| color_eyre::eyre::eyre!("unexpected end of NAR: {e}"))?;
        self.skip_padding(len)?;
        Ok(buf)
    }

    fn read_string(&mut self) -> color_eyre::Result<String> {
        Ok(String::from_utf8(self.read_bytes()?)?)
    }

    fn expect_str(&mut self, expected: &str) -> color_eyre::Result<()> {
        let s = self.read_bytes()?;
        ensure!(
            s == expected.as_bytes(),
            "expected {expected:?} in NAR, got {:?}",
            String::from_utf8_lossy(&s)
        );
        Ok(())
    }
}

/// Parse one `( type ... )` object, including its closing paren.
fn stream_obj<R: std::io::Read, V: NarVisitor>(
    r: &mut StreamReader<'_, R>,
    visitor: &mut V,
    depth: usize,
) -> color_eyre::Result<V::Node> {
    ensure!(
        depth <= MAX_NAR_DEPTH,
        "NAR nested deeper than {MAX_NAR_DEPTH} levels"
    );
    r.expect_str("(")?;
    r.expect_str("type")?;
    let type_str = r.read_string()?;
    match type_str.as_str() {
        "regular" => stream_regular(r, visitor),
        "directory" => stream_directory(r, visitor, depth),
        "symlink" => {
            r.expect_str("target")?;
            let target = r.read_string()?;
            r.expect_str(")")?;
            visitor.symlink(target)
        },
        other => bail!("unknown NAR node type: {other:?}"),
    }
}

fn stream_regular<R: std::io::Read, V: NarVisitor>(
    r: &mut StreamReader<'_, R>,
    visitor: &mut V,
) -> color_eyre::Result<V::Node> {
    let mut executable = false;
    loop {
        let field = r.read_string()?;
        match field.as_str() {
            "executable" => {
                r.read_bytes()?;
                executable = true;
            },
            "contents" => {
                let len = r.read_u64()?;
                let mut contents = std::io::Read::take(&mut *r.inner, len);
                let node = visitor.regular(executable, len, &mut contents)?;
                // Skip whatever the visitor left unread, then make sure the
                // contents were really there.
                std::io::copy(&mut contents, &mut std::io::sink())?;
                ensure!(
                    contents.limit() == 0,
                    "unexpected end of NAR in file contents"
                );
                r.skip_padding(len)?;
                r.expect_str(")")?;
                return Ok(node);
            },
            // Empty file with no contents field.
            ")" => return visitor.regular(executable, 0, &mut std::io::empty()),
            other => bail!("unexpected field in regular file: {other:?}"),
        }
    }
}

fn stream_directory<R: std::io::Read, V: NarVisitor>(
    r: &mut StreamReader<'_, R>,
    visitor: &mut V,
    depth: usize,
) -> color_eyre::Result<V::Node> {
    let mut entries = Vec::new();
    loop {
        let token = r.read_string()?;
        match token.as_str() {
            "entry" => {
                r.expect_str("(")?;
                r.expect_str("name")?;
                let name = r.read_string()?;
                ensure!(
                    !name.is_empty()
                        && name != "."
                        && name != ".."
                        && !name.contains('/')
                        && !name.contains('\0'),
                    "invalid NAR entry name {name:?}"
                );
                r.expect_str("node")?;
                let node = stream_obj(r, visitor, depth + 1)?;
                r.expect_str(")")?;
                entries.push((name, node));
            },
            ")" => return visitor.directory(entries),
            other => bail!("unexpected token in directory: {other:?}"),
        }
    }
}

// --- Writing ---

/// Write a `NarNode` tree to NAR format bytes.
pub fn write_nar(node: &NarNode) -> Vec<u8> {
    let mut buf = Vec::new();
    write_nar_to(&mut buf, node);
    buf
}

/// Write a `NarNode` tree in NAR format to any writer.
fn write_nar_to<W: std::io::Write>(w: &mut W, node: &NarNode) {
    write_str_to(w, "nix-archive-1");
    write_nar_obj_to(w, node);
}

fn write_nar_obj_to<W: std::io::Write>(w: &mut W, node: &NarNode) {
    write_str_to(w, "(");
    write_str_to(w, "type");

    match node {
        NarNode::Regular { executable, data } => {
            write_str_to(w, "regular");
            if *executable {
                write_str_to(w, "executable");
                write_str_to(w, "");
            }
            write_str_to(w, "contents");
            write_bytes_to(w, data);
        },
        NarNode::Directory { entries } => {
            write_str_to(w, "directory");
            for entry in entries {
                write_str_to(w, "entry");
                write_str_to(w, "(");
                write_str_to(w, "name");
                write_str_to(w, &entry.name);
                write_str_to(w, "node");
                write_nar_obj_to(w, &entry.node);
                write_str_to(w, ")");
            }
        },
        NarNode::Symlink { target } => {
            write_str_to(w, "symlink");
            write_str_to(w, "target");
            write_str_to(w, target);
        },
    }

    write_str_to(w, ")");
}

/// Write a length-prefixed, padded string.
fn write_str_to<W: std::io::Write>(w: &mut W, s: &str) {
    write_bytes_to(w, s.as_bytes());
}

/// Write a length-prefixed, padded byte sequence.
fn write_bytes_to<W: std::io::Write>(w: &mut W, data: &[u8]) {
    let len = data.len() as u64;
    // These writes go to Vec<u8> or BufWriter and will not fail.
    let _ = w.write_all(&len.to_le_bytes());
    let _ = w.write_all(data);
    let pad = (8 - (data.len() % 8)) % 8;
    if pad > 0 {
        let _ = w.write_all(&[0u8; 8][..pad]);
    }
}

// --- Streaming CAS NAR writer ---

/// Trait for reading chunk data on demand during streaming NAR writing.
///
/// Implementations can read from disk, network, or memory.
pub trait ChunkReader {
    /// Read the data for a file identified by its blake3 digest.
    ///
    /// Returns the concatenated chunk data for all chunks of this file.
    fn read_file_data(&self, file_digest: &[u8; 32]) -> color_eyre::Result<Vec<u8>>;

    /// Stream file data directly to a writer, one chunk at a time.
    ///
    /// Avoids materializing the full file in memory. The default
    /// implementation falls back to `read_file_data` + `write_all`.
    fn write_file_data_to(
        &self,
        file_digest: &[u8; 32],
        w: &mut dyn std::io::Write,
    ) -> color_eyre::Result<()> {
        let data = self.read_file_data(file_digest)?;
        w.write_all(&data)?;
        Ok(())
    }

    /// Load a CAS directory by its blake3 digest.
    fn load_directory(
        &self,
        digest: &[u8; 32],
    ) -> color_eyre::Result<ekapkgs_protocol::ekapkgs::v1::CaDirectory>;
}

/// Write a NAR by walking a CaNode tree and reading chunks on demand.
///
/// Memory usage is proportional to tree depth rather than total content size:
/// only one file's data is in memory at a time.
pub fn write_nar_streaming<W: std::io::Write>(
    w: &mut W,
    root: &ekapkgs_protocol::ekapkgs::v1::CaNode,
    reader: &dyn ChunkReader,
) -> color_eyre::Result<()> {
    write_str_to(w, "nix-archive-1");
    write_cas_node_streaming(w, root, reader)
}

fn write_cas_node_streaming<W: std::io::Write>(
    w: &mut W,
    ca_node: &ekapkgs_protocol::ekapkgs::v1::CaNode,
    reader: &dyn ChunkReader,
) -> color_eyre::Result<()> {
    use ekapkgs_protocol::ekapkgs::v1::ca_node::Node;

    let node = ca_node
        .node
        .as_ref()
        .ok_or_else(|| color_eyre::eyre::eyre!("CaNode has no node variant"))?;

    write_str_to(w, "(");
    write_str_to(w, "type");

    match node {
        Node::File(file) => {
            let digest = file
                .digest
                .as_ref()
                .ok_or_else(|| color_eyre::eyre::eyre!("CaFileNode missing digest"))?;
            let file_digest = digest
                .to_array()
                .ok_or_else(|| color_eyre::eyre::eyre!("invalid digest length"))?;

            write_str_to(w, "regular");
            if file.executable {
                write_str_to(w, "executable");
                write_str_to(w, "");
            }
            write_str_to(w, "contents");
            // Stream file data chunk-by-chunk. Write the NAR length prefix
            // using the known file size, then stream chunks directly to the
            // writer without materializing the full file in memory.
            let len = file.size;
            let _ = w.write_all(&len.to_le_bytes());
            reader.write_file_data_to(&file_digest, w)?;
            let pad = (8 - (len as usize % 8)) % 8;
            if pad > 0 {
                let _ = w.write_all(&[0u8; 8][..pad]);
            }
        },

        Node::Directory(dir) => {
            let digest = dir
                .digest
                .as_ref()
                .ok_or_else(|| color_eyre::eyre::eyre!("CaDirectoryNode missing digest"))?;
            let dir_digest = digest
                .to_array()
                .ok_or_else(|| color_eyre::eyre::eyre!("invalid digest length"))?;

            write_str_to(w, "directory");
            let ca_dir = reader.load_directory(&dir_digest)?;
            let mut entries: Vec<_> = ca_dir.entries.iter().collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for entry in entries {
                write_str_to(w, "entry");
                write_str_to(w, "(");
                write_str_to(w, "name");
                write_str_to(w, &entry.name);
                write_str_to(w, "node");
                if let Some(child) = &entry.node {
                    write_cas_node_streaming(w, child, reader)?;
                }
                write_str_to(w, ")");
            }
        },

        Node::Symlink(symlink) => {
            write_str_to(w, "symlink");
            write_str_to(w, "target");
            write_str_to(w, &symlink.target);
        },
    }

    write_str_to(w, ")");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree() -> NarNode {
        NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "bin".to_owned(),
                    node: NarNode::Directory {
                        entries: vec![NarDirectoryEntry {
                            name: "hello".to_owned(),
                            node: NarNode::Regular {
                                executable: true,
                                data: b"#!/bin/sh\necho hello\n".to_vec(),
                            },
                        }],
                    },
                },
                NarDirectoryEntry {
                    name: "empty".to_owned(),
                    node: NarNode::Regular {
                        executable: false,
                        data: Vec::new(),
                    },
                },
                NarDirectoryEntry {
                    name: "link".to_owned(),
                    node: NarNode::Symlink {
                        target: "bin/hello".to_owned(),
                    },
                },
            ],
        }
    }

    #[test]
    fn stream_parse_matches_tree_parse() {
        let tree = sample_tree();
        let nar = write_nar(&tree);
        let streamed = parse_nar_stream(&mut nar.as_slice(), &mut TreeBuilder).unwrap();
        assert_eq!(streamed, tree);
        assert_eq!(parse_nar(&nar).unwrap(), tree);
    }

    #[test]
    fn stream_parse_skips_unread_contents() {
        struct Skipper;
        impl NarVisitor for Skipper {
            type Node = u64;

            fn regular(
                &mut self,
                _executable: bool,
                len: u64,
                _contents: &mut dyn std::io::Read,
            ) -> color_eyre::Result<u64> {
                Ok(len)
            }

            fn symlink(&mut self, _target: String) -> color_eyre::Result<u64> {
                Ok(0)
            }

            fn directory(&mut self, entries: Vec<(String, u64)>) -> color_eyre::Result<u64> {
                Ok(entries.iter().map(|(_, n)| n).sum())
            }
        }
        let nar = write_nar(&sample_tree());
        let total = parse_nar_stream(&mut nar.as_slice(), &mut Skipper).unwrap();
        assert_eq!(total, b"#!/bin/sh\necho hello\n".len() as u64);
    }

    #[test]
    fn stream_parse_rejects_truncated_nar() {
        let nar = write_nar(&sample_tree());
        for cut in [8, 40, nar.len() / 2, nar.len() - 8] {
            assert!(
                parse_nar_stream(&mut &nar[..cut], &mut TreeBuilder).is_err(),
                "accepted NAR cut at {cut}"
            );
        }
    }

    #[test]
    fn stream_parse_rejects_bad_entry_names() {
        for name in ["", ".", "..", "a/b"] {
            let tree = NarNode::Directory {
                entries: vec![NarDirectoryEntry {
                    name: name.to_owned(),
                    node: NarNode::Symlink {
                        target: "x".to_owned(),
                    },
                }],
            };
            let nar = write_nar(&tree);
            assert!(
                parse_nar_stream(&mut nar.as_slice(), &mut TreeBuilder).is_err(),
                "accepted entry name {name:?}"
            );
        }
    }

    #[test]
    fn roundtrip_regular_file() {
        let node = NarNode::Regular {
            executable: false,
            data: b"hello world".to_vec(),
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn roundtrip_executable_file() {
        let node = NarNode::Regular {
            executable: true,
            data: b"#!/bin/sh\necho hi\n".to_vec(),
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn roundtrip_empty_file() {
        let node = NarNode::Regular {
            executable: false,
            data: Vec::new(),
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn parse_empty_file_without_contents_field() {
        // Build a NAR manually where a regular file has no "contents" field —
        // just `( type regular )`. This is valid per the NAR spec.
        let mut buf = Vec::new();
        write_str_to(&mut buf, "nix-archive-1");
        write_str_to(&mut buf, "(");
        write_str_to(&mut buf, "type");
        write_str_to(&mut buf, "regular");
        write_str_to(&mut buf, ")");

        let parsed = parse_nar(&buf).unwrap();
        assert_eq!(
            parsed,
            NarNode::Regular {
                executable: false,
                data: Vec::new(),
            }
        );
    }

    #[test]
    fn roundtrip_symlink() {
        let node = NarNode::Symlink {
            target: "/nix/store/abc123-target".to_owned(),
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn roundtrip_empty_directory() {
        let node = NarNode::Directory {
            entries: Vec::new(),
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn roundtrip_directory_with_files() {
        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "a.txt".to_owned(),
                    node: NarNode::Regular {
                        executable: false,
                        data: b"file a".to_vec(),
                    },
                },
                NarDirectoryEntry {
                    name: "b.sh".to_owned(),
                    node: NarNode::Regular {
                        executable: true,
                        data: b"#!/bin/sh\n".to_vec(),
                    },
                },
                NarDirectoryEntry {
                    name: "link".to_owned(),
                    node: NarNode::Symlink {
                        target: "a.txt".to_owned(),
                    },
                },
            ],
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn roundtrip_nested_directories() {
        let node = NarNode::Directory {
            entries: vec![
                NarDirectoryEntry {
                    name: "bin".to_owned(),
                    node: NarNode::Directory {
                        entries: vec![NarDirectoryEntry {
                            name: "hello".to_owned(),
                            node: NarNode::Regular {
                                executable: true,
                                data: b"ELF binary".to_vec(),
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
                                data: b"shared library".to_vec(),
                            },
                        }],
                    },
                },
            ],
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }

    #[test]
    fn write_nar_header() {
        let node = NarNode::Regular {
            executable: false,
            data: b"x".to_vec(),
        };
        let nar = write_nar(&node);
        // First 8 bytes: length of "nix-archive-1" = 13
        assert_eq!(&nar[..8], &13u64.to_le_bytes());
        assert_eq!(&nar[8..21], b"nix-archive-1");
    }

    #[test]
    fn large_file_roundtrip() {
        let data: Vec<u8> = (0..100_000).map(|i| (i % 256) as u8).collect();
        let node = NarNode::Regular {
            executable: false,
            data,
        };
        let nar = write_nar(&node);
        let parsed = parse_nar(&nar).unwrap();
        assert_eq!(node, parsed);
    }
}
