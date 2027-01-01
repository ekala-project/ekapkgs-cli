//! Validation of the path manifest entries a cache server sends.
//!
//! A negotiate response tells the client where to write each NAR
//! (`url`) and what to put in its narinfo. Both come from the server, and
//! the files are written before Nix checks any signature, so a hostile
//! server (or anyone between it and a plain-HTTP client) could otherwise
//! write files outside the staging directory, or add lines to a narinfo.
//! Every entry is checked here before anything is written for it.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{bail, eyre};
use ekapkgs_protocol::ekapkgs::v1::PathManifestEntry;

const STORE_DIR: &str = "/nix/store/";

/// Nix's base-32 alphabet (no e, o, t, u).
const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// Length of the hash part of a store path name.
const HASH_LEN: usize = 32;

/// An entry that passed [`validate`], with the parts callers need.
#[derive(Debug)]
pub struct ValidEntry<'a> {
    pub entry: &'a PathManifestEntry,
    /// The 32-character hash part of the store path.
    pub hash: &'a str,
}

impl ValidEntry<'_> {
    /// Where the NAR goes in a staging directory laid out as a binary
    /// cache. Always inside `staging_dir`.
    pub fn nar_path(&self, staging_dir: &Path) -> PathBuf {
        staging_dir.join(&self.entry.url)
    }

    /// Where the narinfo goes in the staging directory.
    pub fn narinfo_path(&self, staging_dir: &Path) -> PathBuf {
        staging_dir.join(format!("{}.narinfo", self.hash))
    }

    /// Write the NAR and its narinfo into the staging directory.
    pub async fn stage(&self, staging_dir: &Path, nar_data: &[u8]) -> color_eyre::Result<()> {
        let nar_path = self.nar_path(staging_dir);
        if let Some(parent) = nar_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&nar_path, nar_data).await?;
        self.stage_narinfo(staging_dir).await
    }

    /// Write only the narinfo, for a NAR already written to
    /// [`nar_path`](Self::nar_path).
    pub async fn stage_narinfo(&self, staging_dir: &Path) -> color_eyre::Result<()> {
        tokio::fs::write(
            self.narinfo_path(staging_dir),
            crate::download::build_narinfo_text(self.entry),
        )
        .await?;
        Ok(())
    }
}

/// Check that a manifest entry from the server is safe to stage.
///
/// - `store_path` is `/nix/store/<hash>-<name>` with a valid hash and name.
/// - `url` is `nar/<file>`, where `<file>` has no separators and does not start with a dot.
/// - `references` are valid store paths or store path names.
/// - `delta_base_hash` is empty or a valid hash.
/// - No field that goes into the narinfo contains a control character.
pub fn validate(entry: &PathManifestEntry) -> color_eyre::Result<ValidEntry<'_>> {
    let base = entry
        .store_path
        .strip_prefix(STORE_DIR)
        .ok_or_else(|| eyre!("store path {:?} is not in {STORE_DIR}", entry.store_path))?;
    let hash =
        store_path_hash(base).ok_or_else(|| eyre!("invalid store path {:?}", entry.store_path))?;

    if !is_valid_nar_url(&entry.url) {
        bail!("invalid NAR URL {:?} for {}", entry.url, entry.store_path);
    }

    for reference in &entry.references {
        let name = reference.strip_prefix(STORE_DIR).unwrap_or(reference);
        if store_path_hash(name).is_none() {
            bail!("invalid reference {reference:?} in {}", entry.store_path);
        }
    }

    if !entry.delta_base_hash.is_empty() && !is_valid_hash(&entry.delta_base_hash) {
        bail!(
            "invalid delta base hash {:?} for {}",
            entry.delta_base_hash,
            entry.store_path
        );
    }

    let narinfo_fields = [
        ("NarHash", &entry.nar_hash),
        ("FileHash", &entry.file_hash),
        ("CA", &entry.ca),
    ];
    for (field, value) in narinfo_fields {
        if has_control_char(value) {
            bail!(
                "{field} for {} contains a control character",
                entry.store_path
            );
        }
    }
    if entry.signatures.iter().any(|s| has_control_char(s)) {
        bail!(
            "a signature for {} contains a control character",
            entry.store_path
        );
    }

    Ok(ValidEntry { entry, hash })
}

/// The hash part of a store path name (`<hash>-<name>`), if the whole
/// name is valid.
fn store_path_hash(base: &str) -> Option<&str> {
    let (hash, name) = base.split_once('-')?;
    (is_valid_hash(hash) && is_valid_name(name)).then_some(hash)
}

fn is_valid_hash(s: &str) -> bool {
    s.len() == HASH_LEN && s.bytes().all(|b| NIX_BASE32.contains(&b))
}

/// The characters Nix allows in the name part of a store path.
fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

/// `nar/<file>` with a plain file name. Lenient about the file name
/// itself (caches use base-32 file hashes and several compression
/// suffixes) but it can't leave the `nar` directory.
fn is_valid_nar_url(url: &str) -> bool {
    let Some(file) = url.strip_prefix("nar/") else {
        return false;
    };
    !file.is_empty()
        && !file.starts_with('.')
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
}

fn has_control_char(s: &str) -> bool {
    s.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0c0z0v8rjx0bxl5bh5wbw5kd5z8z8a1q";

    fn entry() -> PathManifestEntry {
        PathManifestEntry {
            store_path: format!("/nix/store/{HASH}-hello-2.12.1"),
            url: format!("nar/{HASH}.nar.zst"),
            nar_hash: "sha256:1b0iq7dn4lrrxyk1j0ijpcm1b0dqqkqvjkv0nvd9cysqm2hx4fwm".to_owned(),
            references: vec![
                format!("/nix/store/{HASH}-glibc-2.40"),
                format!("{HASH}-hello-2.12.1"),
            ],
            signatures: vec!["cache-1:abc+/=".to_owned()],
            ..Default::default()
        }
    }

    #[test]
    fn accepts_a_normal_entry() {
        let e = entry();
        let valid = validate(&e).unwrap();
        assert_eq!(valid.hash, HASH);
        let staging = Path::new("/tmp/staging");
        assert_eq!(
            valid.nar_path(staging),
            PathBuf::from(format!("/tmp/staging/nar/{HASH}.nar.zst"))
        );
        assert_eq!(
            valid.narinfo_path(staging),
            PathBuf::from(format!("/tmp/staging/{HASH}.narinfo"))
        );
    }

    #[test]
    fn accepts_other_compression_suffixes() {
        for url in [
            "nar/x.nar",
            "nar/x.nar.xz",
            "nar/x.nar.bz2",
            "nar/x.nar.zst",
        ] {
            let e = PathManifestEntry {
                url: url.to_owned(),
                ..entry()
            };
            assert!(validate(&e).is_ok(), "{url}");
        }
    }

    #[test]
    fn rejects_urls_that_leave_the_nar_directory() {
        for url in [
            "/root/.ssh/authorized_keys",
            "../../etc/passwd",
            "nar/../../etc/passwd",
            "nar/..",
            "nar/.",
            "nar/",
            "nar/a/b.nar",
            "nar/.hidden",
            "nar\\..\\x",
            "x.nar",
            "nar/x.nar\nStorePath: /nix/store/evil",
        ] {
            let e = PathManifestEntry {
                url: url.to_owned(),
                ..entry()
            };
            assert!(validate(&e).is_err(), "{url:?} was accepted");
        }
    }

    #[test]
    fn rejects_bad_store_paths() {
        for path in [
            "/etc/passwd",
            "/nix/store/../../etc/passwd",
            "/nix/store/short-name",
            &format!("/nix/store/{HASH}"),
            &format!("/nix/store/{HASH}-"),
            &format!("/nix/store/{HASH}-.hidden"),
            &format!("/nix/store/{HASH}-a/b"),
            &format!("/nix/store/{HASH}-a\nURL: x"),
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-not-base32",
        ] {
            let e = PathManifestEntry {
                store_path: path.to_owned(),
                ..entry()
            };
            assert!(validate(&e).is_err(), "{path:?} was accepted");
        }
    }

    #[test]
    fn rejects_bad_references() {
        let e = PathManifestEntry {
            references: vec!["../../x".to_owned()],
            ..entry()
        };
        assert!(validate(&e).is_err());
    }

    #[test]
    fn rejects_bad_delta_base_hash() {
        let e = PathManifestEntry {
            delta_base_hash: "../../../etc".to_owned(),
            ..entry()
        };
        assert!(validate(&e).is_err());

        let e = PathManifestEntry {
            delta_base_hash: HASH.to_owned(),
            ..entry()
        };
        assert!(validate(&e).is_ok());
    }

    #[test]
    fn rejects_newlines_in_narinfo_fields() {
        let e = PathManifestEntry {
            nar_hash: "sha256:x\nReferences: evil".to_owned(),
            ..entry()
        };
        assert!(validate(&e).is_err());

        let e = PathManifestEntry {
            ca: "fixed:x\r\nSig: evil".to_owned(),
            ..entry()
        };
        assert!(validate(&e).is_err());

        let e = PathManifestEntry {
            signatures: vec!["k:sig\nStorePath: x".to_owned()],
            ..entry()
        };
        assert!(validate(&e).is_err());
    }

    #[tokio::test]
    async fn stage_writes_inside_the_staging_directory() {
        let dir = tempfile::tempdir().unwrap();
        let e = entry();
        validate(&e)
            .unwrap()
            .stage(dir.path(), b"nar")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join(format!("nar/{HASH}.nar.zst"))).unwrap(),
            b"nar"
        );
        let narinfo = std::fs::read_to_string(dir.path().join(format!("{HASH}.narinfo"))).unwrap();
        assert!(narinfo.starts_with(&format!("StorePath: /nix/store/{HASH}-hello-2.12.1\n")));
    }
}
