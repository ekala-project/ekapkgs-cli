use std::path::PathBuf;

use super::{NarInfo, StorageBackend};

/// Storage backend that reads from a pre-populated binary cache directory.
///
/// Expects the standard layout: `{root}/{hash}.narinfo` and `{root}/nar/...`.
pub struct FilesystemBackend {
    root: PathBuf,
}

impl FilesystemBackend {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Resolve a subpath under the root, ensuring it stays within bounds.
    /// Returns `None` if the resolved path would escape the root directory.
    fn safe_join(&self, subpath: &str) -> Option<PathBuf> {
        // Reject obvious traversal patterns before touching the filesystem.
        if subpath.contains("..") || subpath.contains('\0') {
            return None;
        }
        let joined = self.root.join(subpath);
        // Canonicalize to resolve any symlinks; fall back to the joined path
        // if the file doesn't exist yet (for writes).
        let resolved = joined.canonicalize().unwrap_or_else(|_| joined.clone());
        let root_resolved = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        if resolved.starts_with(&root_resolved) {
            Some(joined)
        } else {
            None
        }
    }

    /// The raw narinfo text for a store path hash.
    fn get_narinfo_text(&self, hash: &str) -> color_eyre::Result<Option<String>> {
        let path = self.root.join(format!("{hash}.narinfo"));
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read_to_string(path)?))
    }
}

impl StorageBackend for FilesystemBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> &'static str {
        "filesystem"
    }

    fn has_narinfo(&self, hash: &str) -> color_eyre::Result<bool> {
        let path = self.root.join(format!("{hash}.narinfo"));
        Ok(path.exists())
    }

    fn get_narinfo(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        let Some(text) = self.get_narinfo_text(hash)? else {
            return Ok(None);
        };
        Ok(NarInfo::parse(&text))
    }

    fn get_nar(&self, file_path: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        if self.write_nar_to(file_path, &mut buf)? {
            Ok(Some(buf))
        } else {
            Ok(None)
        }
    }

    fn has_nar(&self, file_path: &str) -> color_eyre::Result<bool> {
        let Some(path) = self.safe_join(file_path) else {
            return Ok(false);
        };
        Ok(path.exists())
    }

    fn write_nar_to(
        &self,
        file_path: &str,
        w: &mut dyn std::io::Write,
    ) -> color_eyre::Result<bool> {
        let Some(path) = self.safe_join(file_path) else {
            tracing::warn!("Rejected NAR path traversal attempt: {file_path}");
            return Ok(false);
        };
        if !path.exists() {
            return Ok(false);
        }
        let mut file = std::fs::File::open(path)?;
        std::io::copy(&mut file, w)?;
        Ok(true)
    }

    fn put_narinfo(&self, hash: &str, content: &str) -> color_eyre::Result<bool> {
        let path = self.root.join(format!("{hash}.narinfo"));
        std::fs::write(path, content)?;
        Ok(true)
    }

    fn put_nar(&self, file_path: &str, data: &[u8]) -> color_eyre::Result<bool> {
        let Some(path) = self.safe_join(file_path) else {
            tracing::warn!("Rejected NAR write path traversal attempt: {file_path}");
            return Err(color_eyre::eyre::eyre!("invalid NAR path"));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, data)?;
        Ok(true)
    }

    /// Stream the NAR into a temporary file next to its destination and
    /// rename it into place, so the upload isn't held in memory and a
    /// failed one leaves no partial NAR behind.
    fn put_nar_from(
        &self,
        file_path: &str,
        reader: &mut dyn std::io::Read,
    ) -> color_eyre::Result<bool> {
        let Some(path) = self.safe_join(file_path) else {
            tracing::warn!("Rejected NAR write path traversal attempt: {file_path}");
            return Err(color_eyre::eyre::eyre!("invalid NAR path"));
        };
        let parent = path
            .parent()
            .ok_or_else(|| color_eyre::eyre::eyre!("invalid NAR path"))?;
        std::fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        std::io::copy(reader, &mut tmp)?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(true)
    }
}
