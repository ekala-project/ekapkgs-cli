use ekapkgs_nix::store::PathInfo;

use super::{NarInfo, StorageBackend};

/// Storage backend that serves directly from the local `/nix/store`.
///
/// Equivalent to `nix-serve`: queries the nix daemon for path metadata
/// and streams NARs on-the-fly via `nix-store --dump`.
pub struct NixStoreBackend;

impl NixStoreBackend {
    pub fn new() -> Self {
        Self
    }

    /// Resolve a hash prefix to a full store path using `nix path-info`.
    fn resolve_path(&self, hash: &str) -> color_eyre::Result<Option<String>> {
        Ok(self.get_path_info(hash)?.map(|(path, _)| path))
    }

    /// The store path and path info for a hash, or `None` if it isn't valid.
    fn get_path_info(&self, hash: &str) -> color_eyre::Result<Option<(String, PathInfo)>> {
        match ekapkgs_nix::store::path_info(&[format!("/nix/store/{hash}")], &[]) {
            Ok(infos) => Ok(infos.into_iter().next()),
            Err(ekapkgs_nix::NixError::Failed { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

impl StorageBackend for NixStoreBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> &'static str {
        "nix-store"
    }

    fn has_narinfo(&self, hash: &str) -> color_eyre::Result<bool> {
        Ok(self.resolve_path(hash)?.is_some())
    }

    fn get_narinfo(&self, hash: &str) -> color_eyre::Result<Option<NarInfo>> {
        let Some((store_path, info)) = self.get_path_info(hash)? else {
            return Ok(None);
        };

        // Construct a NarInfo from the nix path-info JSON.
        // The URL is synthesized for on-the-fly NAR streaming.
        Ok(Some(NarInfo {
            store_path,
            url: format!("nar/{hash}.nar"),
            compression: "none".to_owned(),
            file_hash: String::new(),
            file_size: 0,
            nar_hash: info.nar_hash,
            nar_size: info.nar_size,
            references: info.references,
            deriver: info.deriver,
            signatures: info.signatures,
            ca: info.ca,
        }))
    }

    fn get_nar(&self, file_path: &str) -> color_eyre::Result<Option<Vec<u8>>> {
        // Expected format: nar/{hash}.nar or nar/{hash}.nar.zst
        let hash = super::nar_file_hash(file_path);

        let Some(store_path) = self.resolve_path(hash)? else {
            return Ok(None);
        };

        // Use nix-store --dump to produce NAR output.
        let output = std::process::Command::new("nix-store")
            .arg("--dump")
            .arg(&store_path)
            .output()?;

        if !output.status.success() {
            return Ok(None);
        }

        Ok(Some(output.stdout))
    }
}
