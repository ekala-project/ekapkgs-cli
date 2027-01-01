//! Per-directory environment manifest (`.ekapkgs-env.toml`), the shadow
//! directory, env services and the environment trust database.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{
    FileLock, Named, TomlFile, add_named, atomic_write, default_flake, default_manifest_version,
    load_toml, remove_named, save_toml,
};

// ---------------------------------------------------------------------------
// Directory environment manifest (.ekapkgs-env.toml)
// ---------------------------------------------------------------------------

/// Per-directory environment manifest.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EnvManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default = "default_flake")]
    pub flake: String,
    #[serde(default)]
    pub packages: Vec<EnvPackageEntry>,
    /// Flake dev shells to compose into the environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flakes: Vec<EnvFlakeEntry>,
}

impl Default for EnvManifest {
    fn default() -> Self {
        Self {
            version: default_manifest_version(),
            flake: default_flake(),
            packages: Vec::new(),
            flakes: Vec::new(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EnvPackageEntry {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flake: Option<String>,
}

impl Named for EnvPackageEntry {
    fn name(&self) -> &str {
        &self.name
    }
}

impl Named for EnvFlakeEntry {
    fn name(&self) -> &str {
        &self.ref_
    }
}

/// A flake dev shell to include in the environment.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EnvFlakeEntry {
    /// Flake reference (e.g., `.`, `github:user/repo`, `path:../other`).
    pub ref_: String,
    /// Dev shell attribute to use (default: `default`).
    #[serde(default = "default_devshell")]
    pub devshell: String,
    /// Pin to a specific revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Override flake inputs (e.g., `nixpkgs` → a pinned ref).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub inputs: std::collections::HashMap<String, String>,
}

fn default_devshell() -> String {
    "default".to_owned()
}

/// Name of the manifest file in a project directory.
pub const ENV_MANIFEST_NAME: &str = ".ekapkgs-env.toml";

/// Name of the services manifest in the shadow directory.
pub const ENV_SERVICES_NAME: &str = "services.toml";

// ---------------------------------------------------------------------------
// Env root resolution & shadow directory
// ---------------------------------------------------------------------------

/// Resolve the environment root for the current directory.
///
/// Tries `git rev-parse --show-toplevel` first to use the git repo root.
/// Falls back to the current working directory if not in a git repo.
pub fn resolve_env_root() -> color_eyre::Result<PathBuf> {
    if let Some(git_root) = git_toplevel() {
        return Ok(git_root);
    }
    std::env::current_dir()
        .map_err(|e| color_eyre::eyre::eyre!("failed to determine current directory: {e}"))
}

/// Run `git rev-parse --show-toplevel` and return the path if successful.
fn git_toplevel() -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// Compute the shadow directory for a given env root.
///
/// Shadow directories live at `~/.config/ekapkgs/shadows/<hash>/` and
/// store service configs, process-compose YAML, and metadata for
/// projects that don't have an `.ekapkgs-env.toml` in-tree.
pub fn shadow_dir(env_root: &Path) -> color_eyre::Result<PathBuf> {
    let config_dir = crate::dirs::config_dir();
    let canonical = env_root
        .canonicalize()
        .unwrap_or_else(|_| env_root.to_path_buf());
    let hash = {
        let h = blake3::hash(canonical.to_string_lossy().as_bytes());
        h.to_hex().as_str()[..32].to_owned()
    };
    let dir = config_dir.join("shadows").join(hash);
    std::fs::create_dir_all(&dir)?;

    // Write metadata so we can detect out-of-tree usage.
    let meta_path = dir.join("meta.toml");
    if !meta_path.exists() {
        let meta = ShadowMeta {
            env_root: canonical.to_string_lossy().into_owned(),
        };
        let contents = toml::to_string_pretty(&meta)?;
        atomic_write(&meta_path, &contents)?;
    }

    Ok(dir)
}

/// Check if the current env root matches the shadow directory's recorded
/// root. Returns the stored root path if they differ (out-of-tree).
pub fn check_out_of_tree(env_root: &Path) -> Option<String> {
    let dir = shadow_dir(env_root).ok()?;
    let meta_path = dir.join("meta.toml");
    let contents = std::fs::read_to_string(meta_path).ok()?;
    let meta: ShadowMeta = toml::from_str(&contents).ok()?;
    let canonical = env_root
        .canonicalize()
        .unwrap_or_else(|_| env_root.to_path_buf());
    if meta.env_root != canonical.to_string_lossy().as_ref() {
        Some(meta.env_root)
    } else {
        None
    }
}

/// Metadata stored alongside shadow configs for provenance tracking.
#[derive(Debug, Serialize, Deserialize)]
struct ShadowMeta {
    /// The canonical path of the git root this shadow dir was created for.
    env_root: String,
}

// ---------------------------------------------------------------------------
// Env services manifest (stored in shadow dir)
// ---------------------------------------------------------------------------

/// Per-project services manifest for dev shell environments.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct EnvServices {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub services: Vec<EnvServiceEntry>,
}

/// A service entry in the env services manifest.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EnvServiceEntry {
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// Health check command to verify the service is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<String>,
    /// Signal to send when stopping the service (e.g., SIGTERM, SIGQUIT).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
}

impl Named for EnvServiceEntry {
    fn name(&self) -> &str {
        &self.name
    }
}

impl EnvServices {
    /// Load from the shadow directory for the given env root.
    pub fn load(env_root: &Path) -> color_eyre::Result<Self> {
        load_toml(&shadow_dir(env_root)?.join(ENV_SERVICES_NAME))
    }

    /// Save to the shadow directory for the given env root.
    pub fn save(&self, env_root: &Path) -> color_eyre::Result<()> {
        save_toml(&shadow_dir(env_root)?.join(ENV_SERVICES_NAME), self)
    }

    /// Path to the process-compose YAML in the shadow directory.
    pub fn process_compose_path(env_root: &Path) -> color_eyre::Result<PathBuf> {
        Ok(shadow_dir(env_root)?.join("process-compose.yaml"))
    }

    /// Add a service if not already present.
    pub fn add(&mut self, entry: EnvServiceEntry) -> bool {
        add_named(&mut self.services, entry)
    }

    /// Remove a service by name.
    pub fn remove(&mut self, name: &str) -> bool {
        remove_named(&mut self.services, name)
    }

    /// Write the process-compose YAML to the shadow directory.
    pub fn write_process_compose(&self, env_root: &Path) -> color_eyre::Result<PathBuf> {
        let pc_path = Self::process_compose_path(env_root)?;
        let yaml = self.to_process_compose_yaml(env_root);
        std::fs::write(&pc_path, yaml)?;
        Ok(pc_path)
    }
}

impl EnvManifest {
    /// Load from a specific directory.
    pub fn load_from(dir: &Path) -> color_eyre::Result<Self> {
        let path = dir.join(ENV_MANIFEST_NAME);
        if path.exists() {
            let contents = std::fs::read_to_string(&path)?;
            Ok(toml::from_str(&contents)?)
        } else {
            Err(color_eyre::eyre::eyre!(
                "No {ENV_MANIFEST_NAME} found in {}",
                dir.display()
            ))
        }
    }

    /// Load from a specific directory while holding an exclusive lock.
    ///
    /// The returned [`FileLock`] must be held until all modifications
    /// are saved.  Dropping it releases the lock.
    pub fn load_from_locked(dir: &Path) -> color_eyre::Result<(Self, FileLock)> {
        let lock = FileLock::acquire(&dir.join(ENV_MANIFEST_NAME))?;
        let manifest = Self::load_from(dir)?;
        Ok((manifest, lock))
    }

    /// Save to a specific directory.
    pub fn save_to(&self, dir: &Path) -> color_eyre::Result<()> {
        let path = dir.join(ENV_MANIFEST_NAME);
        let contents = toml::to_string_pretty(self)?;
        atomic_write(&path, &contents)?;
        Ok(())
    }

    /// Add a package if not already present. Returns `true` if added.
    pub fn add(&mut self, entry: EnvPackageEntry) -> bool {
        add_named(&mut self.packages, entry)
    }

    /// Remove a package by name. Returns `true` if it was present.
    pub fn remove(&mut self, name: &str) -> bool {
        remove_named(&mut self.packages, name)
    }

    /// Resolve the full nix installable for a package entry.
    pub fn resolve_installable(&self, entry: &EnvPackageEntry) -> String {
        let flake = entry.flake.as_deref().unwrap_or(&self.flake);
        format!("{flake}#{}", entry.name)
    }

    /// Add a flake entry if not already present. Returns `true` if added.
    pub fn add_flake(&mut self, entry: EnvFlakeEntry) -> bool {
        add_named(&mut self.flakes, entry)
    }

    /// Remove a flake entry by ref. Returns `true` if it was present.
    pub fn remove_flake(&mut self, ref_: &str) -> bool {
        remove_named(&mut self.flakes, ref_)
    }

    /// Hash the manifest contents for trust verification.
    pub fn content_hash(dir: &Path) -> color_eyre::Result<String> {
        let path = dir.join(ENV_MANIFEST_NAME);
        let contents = std::fs::read(&path)?;
        let h = blake3::hash(&contents);
        Ok(h.to_hex().as_str()[..64].to_owned())
    }

    /// Compute the env cache directory for a given project directory.
    pub fn env_dir_path(dir: &Path) -> color_eyre::Result<PathBuf> {
        let cache_dir = crate::dirs::cache_dir();
        let dir_canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let hash = {
            let h = blake3::hash(dir_canonical.to_string_lossy().as_bytes());
            h.to_hex().as_str()[..32].to_owned()
        };
        let env_dir = cache_dir.join("envs").join(hash);
        std::fs::create_dir_all(&env_dir)?;
        Ok(env_dir)
    }

    /// Compute the profile path for a given directory under the cache.
    pub fn profile_path(dir: &Path) -> color_eyre::Result<PathBuf> {
        Ok(Self::env_dir_path(dir)?.join("profile"))
    }
}

// ---------------------------------------------------------------------------
// Environment trust database
// ---------------------------------------------------------------------------

/// Maps canonical directory paths to the blake3 hash of their manifest at
/// the time `env allow` was run.  Stored at `~/.config/ekapkgs/trusted-envs.toml`.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TrustedEnvs {
    #[serde(default)]
    pub entries: std::collections::HashMap<String, String>,
}

impl TomlFile for TrustedEnvs {
    fn path() -> PathBuf {
        crate::dirs::config_dir().join("trusted-envs.toml")
    }
}

impl TrustedEnvs {
    /// Mark a directory as trusted with the current manifest hash.
    pub fn allow(&mut self, dir: &Path) -> color_eyre::Result<()> {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let hash = EnvManifest::content_hash(dir)?;
        self.entries
            .insert(canonical.to_string_lossy().into_owned(), hash);
        Ok(())
    }

    /// Remove trust for a directory.
    pub fn disallow(&mut self, dir: &Path) {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        self.entries.remove(canonical.to_string_lossy().as_ref());
    }

    /// Check if a directory's manifest is trusted (hash matches).
    pub fn is_trusted(&self, dir: &Path) -> bool {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let key = canonical.to_string_lossy();
        let Some(stored_hash) = self.entries.get(key.as_ref()) else {
            return false;
        };
        let Ok(current_hash) = EnvManifest::content_hash(dir) else {
            return false;
        };
        *stored_hash == current_hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // EnvManifest
    // -----------------------------------------------------------------------

    #[test]
    fn env_manifest_default() {
        let em = EnvManifest::default();
        assert_eq!(em.version, 1);
        assert_eq!(em.flake, "nixpkgs");
        assert!(em.packages.is_empty());
        assert!(em.flakes.is_empty());
    }

    #[test]
    fn env_manifest_add_remove_packages() {
        let mut em = EnvManifest::default();
        assert!(em.add(EnvPackageEntry {
            name: "fd".into(),
            flake: None,
        }));
        assert!(em.add(EnvPackageEntry {
            name: "rg".into(),
            flake: None,
        }));
        assert!(!em.add(EnvPackageEntry {
            name: "fd".into(),
            flake: None,
        }));
        assert_eq!(em.packages.len(), 2);
        assert!(em.remove("fd"));
        assert_eq!(em.packages.len(), 1);
        assert_eq!(em.packages[0].name, "rg");
    }

    #[test]
    fn env_manifest_add_remove_flakes() {
        let mut em = EnvManifest::default();
        let entry = EnvFlakeEntry {
            ref_: ".".into(),
            devshell: "default".into(),
            rev: None,
            inputs: std::collections::HashMap::new(),
        };
        assert!(em.add_flake(entry.clone()));
        assert!(!em.add_flake(entry)); // dedup by ref_
        assert_eq!(em.flakes.len(), 1);
        assert!(em.remove_flake("."));
        assert!(em.flakes.is_empty());
        assert!(!em.remove_flake(".")); // already gone
    }

    #[test]
    fn env_manifest_resolve_installable() {
        let em = EnvManifest::default();
        let entry = EnvPackageEntry {
            name: "jq".into(),
            flake: None,
        };
        assert_eq!(em.resolve_installable(&entry), "nixpkgs#jq");
    }

    #[test]
    fn env_manifest_save_load_roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut em = EnvManifest::default();
        em.add(EnvPackageEntry {
            name: "jq".into(),
            flake: None,
        });
        em.flakes.push(EnvFlakeEntry {
            ref_: "github:user/repo".into(),
            devshell: "python".into(),
            rev: Some("abc123".into()),
            inputs: [("nixpkgs".into(), "github:NixOS/nixpkgs/nixos-24.05".into())]
                .into_iter()
                .collect(),
        });

        em.save_to(dir.path()).unwrap();
        let loaded = EnvManifest::load_from(dir.path()).unwrap();

        assert_eq!(loaded.packages.len(), 1);
        assert_eq!(loaded.packages[0].name, "jq");
        assert_eq!(loaded.flakes.len(), 1);
        assert_eq!(loaded.flakes[0].ref_, "github:user/repo");
        assert_eq!(loaded.flakes[0].devshell, "python");
        assert_eq!(loaded.flakes[0].rev.as_deref(), Some("abc123"));
        assert_eq!(
            loaded.flakes[0].inputs.get("nixpkgs").map(String::as_str),
            Some("github:NixOS/nixpkgs/nixos-24.05")
        );
    }

    #[test]
    fn env_manifest_load_missing_returns_error() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(EnvManifest::load_from(dir.path()).is_err());
    }

    #[test]
    fn env_manifest_toml_format_packages_only() {
        let mut em = EnvManifest::default();
        em.add(EnvPackageEntry {
            name: "jq".into(),
            flake: None,
        });
        let toml_str = toml::to_string_pretty(&em).unwrap();
        // Should not contain [[flakes]] when empty.
        assert!(!toml_str.contains("[[flakes]]"));
        assert!(toml_str.contains("[[packages]]"));
        assert!(toml_str.contains("name = \"jq\""));
    }

    #[test]
    fn env_manifest_toml_format_with_flakes() {
        let mut em = EnvManifest::default();
        em.flakes.push(EnvFlakeEntry {
            ref_: ".".into(),
            devshell: "default".into(),
            rev: None,
            inputs: std::collections::HashMap::new(),
        });
        let toml_str = toml::to_string_pretty(&em).unwrap();
        assert!(toml_str.contains("[[flakes]]"));
        assert!(toml_str.contains("ref_ = \".\""));
    }

    #[test]
    fn env_manifest_deserialize_packages_only() {
        let toml_str = r#"
            version = 1
            flake = "nixpkgs"

            [[packages]]
            name = "jq"
        "#;
        let em: EnvManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(em.packages.len(), 1);
        assert!(em.flakes.is_empty());
    }

    #[test]
    fn env_manifest_deserialize_full() {
        let toml_str = r#"
            version = 1
            flake = "nixpkgs"

            [[packages]]
            name = "jq"

            [[packages]]
            name = "my-tool"
            flake = "github:user/repo"

            [[flakes]]
            ref_ = "."
            devshell = "default"

            [[flakes]]
            ref_ = "github:other/flake"
            devshell = "python"
            rev = "deadbeef"

            [flakes.inputs]
            nixpkgs = "github:NixOS/nixpkgs/nixos-24.05"
        "#;
        let em: EnvManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(em.packages.len(), 2);
        assert_eq!(em.flakes.len(), 2);
        assert_eq!(em.flakes[0].ref_, ".");
        assert_eq!(em.flakes[1].rev.as_deref(), Some("deadbeef"));
        assert_eq!(
            em.flakes[1].inputs.get("nixpkgs").map(String::as_str),
            Some("github:NixOS/nixpkgs/nixos-24.05")
        );
    }

    #[test]
    fn env_manifest_devshell_defaults_to_default() {
        let toml_str = r#"
            [[flakes]]
            ref_ = "."
        "#;
        let em: EnvManifest = toml::from_str(toml_str).unwrap();
        assert_eq!(em.flakes[0].devshell, "default");
    }

    #[test]
    fn env_manifest_content_hash_changes_on_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut em = EnvManifest::default();
        em.save_to(dir.path()).unwrap();

        let hash1 = EnvManifest::content_hash(dir.path()).unwrap();

        em.add(EnvPackageEntry {
            name: "ripgrep".into(),
            flake: None,
        });
        em.save_to(dir.path()).unwrap();

        let hash2 = EnvManifest::content_hash(dir.path()).unwrap();
        assert_ne!(hash1, hash2);
    }

    // -----------------------------------------------------------------------
    // TrustedEnvs
    // -----------------------------------------------------------------------

    #[test]
    fn trusted_envs_allow_and_check() {
        let dir = tempfile::TempDir::new().unwrap();
        let em = EnvManifest::default();
        em.save_to(dir.path()).unwrap();

        let mut trusted = TrustedEnvs::default();
        trusted.allow(dir.path()).unwrap();
        assert!(trusted.is_trusted(dir.path()));
    }

    #[test]
    fn trusted_envs_not_trusted_when_absent() {
        let dir = tempfile::TempDir::new().unwrap();
        let em = EnvManifest::default();
        em.save_to(dir.path()).unwrap();

        let trusted = TrustedEnvs::default();
        assert!(!trusted.is_trusted(dir.path()));
    }

    #[test]
    fn trusted_envs_invalidated_by_manifest_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut em = EnvManifest::default();
        em.save_to(dir.path()).unwrap();

        let mut trusted = TrustedEnvs::default();
        trusted.allow(dir.path()).unwrap();
        assert!(trusted.is_trusted(dir.path()));

        // Edit the manifest — trust should be invalidated.
        em.add(EnvPackageEntry {
            name: "new-pkg".into(),
            flake: None,
        });
        em.save_to(dir.path()).unwrap();
        assert!(!trusted.is_trusted(dir.path()));
    }

    #[test]
    fn trusted_envs_disallow() {
        let dir = tempfile::TempDir::new().unwrap();
        let em = EnvManifest::default();
        em.save_to(dir.path()).unwrap();

        let mut trusted = TrustedEnvs::default();
        trusted.allow(dir.path()).unwrap();
        assert!(trusted.is_trusted(dir.path()));

        trusted.disallow(dir.path());
        assert!(!trusted.is_trusted(dir.path()));
    }

    #[test]
    fn trusted_envs_toml_roundtrip() {
        let mut trusted = TrustedEnvs::default();
        trusted.entries.insert("/some/path".into(), "abc123".into());

        let toml_str = toml::to_string_pretty(&trusted).unwrap();
        let parsed: TrustedEnvs = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            parsed.entries.get("/some/path").map(String::as_str),
            Some("abc123")
        );
    }

    // -----------------------------------------------------------------------
    // EnvFlakeEntry pinning
    // -----------------------------------------------------------------------

    #[test]
    fn env_flake_entry_pinned_serialization() {
        let entry = EnvFlakeEntry {
            ref_: "github:NixOS/nixpkgs".into(),
            devshell: "default".into(),
            rev: Some("abc123def456".into()),
            inputs: std::collections::HashMap::new(),
        };
        let toml_str = toml::to_string_pretty(&entry).unwrap();
        assert!(toml_str.contains("rev = \"abc123def456\""));
    }

    #[test]
    fn env_flake_entry_unpinned_omits_rev() {
        let entry = EnvFlakeEntry {
            ref_: ".".into(),
            devshell: "default".into(),
            rev: None,
            inputs: std::collections::HashMap::new(),
        };
        let toml_str = toml::to_string_pretty(&entry).unwrap();
        assert!(!toml_str.contains("rev"));
    }

    #[test]
    fn env_flake_entry_with_input_overrides() {
        let entry = EnvFlakeEntry {
            ref_: "github:user/repo".into(),
            devshell: "default".into(),
            rev: None,
            inputs: [("nixpkgs".into(), "github:NixOS/nixpkgs/nixos-24.05".into())]
                .into_iter()
                .collect(),
        };
        let toml_str = toml::to_string_pretty(&entry).unwrap();
        assert!(toml_str.contains("[inputs]"));
        assert!(toml_str.contains("nixpkgs = \"github:NixOS/nixpkgs/nixos-24.05\""));
    }

    #[test]
    fn env_manifest_multiple_flakes_composable() {
        let mut em = EnvManifest::default();
        em.add_flake(EnvFlakeEntry {
            ref_: ".".into(),
            devshell: "default".into(),
            rev: None,
            inputs: std::collections::HashMap::new(),
        });
        em.add_flake(EnvFlakeEntry {
            ref_: "github:user/rust-tools".into(),
            devshell: "default".into(),
            rev: Some("abc123".into()),
            inputs: std::collections::HashMap::new(),
        });
        em.add_flake(EnvFlakeEntry {
            ref_: "github:another/devenv".into(),
            devshell: "python".into(),
            rev: None,
            inputs: [("nixpkgs".into(), "github:NixOS/nixpkgs/nixos-24.05".into())]
                .into_iter()
                .collect(),
        });

        assert_eq!(em.flakes.len(), 3);

        // Roundtrip through TOML.
        let toml_str = toml::to_string_pretty(&em).unwrap();
        let parsed: EnvManifest = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.flakes.len(), 3);
        assert_eq!(parsed.flakes[0].ref_, ".");
        assert_eq!(parsed.flakes[1].rev.as_deref(), Some("abc123"));
        assert_eq!(parsed.flakes[2].devshell, "python");
        assert!(parsed.flakes[2].inputs.contains_key("nixpkgs"));
    }

    #[test]
    fn env_manifest_profile_path_deterministic() {
        let dir = tempfile::TempDir::new().unwrap();
        let path1 = EnvManifest::profile_path(dir.path()).unwrap();
        let path2 = EnvManifest::profile_path(dir.path()).unwrap();
        assert_eq!(path1, path2);
    }

    #[test]
    fn env_manifest_profile_path_differs_per_dir() {
        let dir1 = tempfile::TempDir::new().unwrap();
        let dir2 = tempfile::TempDir::new().unwrap();
        let path1 = EnvManifest::profile_path(dir1.path()).unwrap();
        let path2 = EnvManifest::profile_path(dir2.path()).unwrap();
        assert_ne!(path1, path2);
    }
}
