use std::io::Write;
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Write contents to a file atomically using write-then-rename.
///
/// Writes to a temporary file in the same directory, then renames it
/// over the target path. This ensures readers never see a truncated file
/// on crash or power loss.
pub(crate) fn atomic_write(path: &Path, contents: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(contents.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}

const NIX_STORE: &str = "/nix/store";

/// Follow `path` through any chain of symlinks to the file it names, which
/// need not exist yet.
///
/// Unlike [`std::fs::canonicalize`], this works for a dangling link, and it
/// resolves only the links, not the directories along the way.
fn resolve_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    // The limit Linux uses for a path lookup (`MAXSYMLINKS`).
    const MAX_LINKS: usize = 40;

    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&path)?;
                // A relative target is relative to the link's directory;
                // `join` keeps an absolute one as it is.
                path = path.parent().unwrap_or(Path::new(".")).join(target);
            },
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other(format!(
        "{}: too many levels of symbolic links",
        path.display()
    )))
}

/// [`atomic_write`] for a file only its owner may read or write (mode
/// `0600` on Unix), whatever mode the file it replaces had.
fn atomic_write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(contents.as_bytes())?;
    tmp.persist(path)?;
    Ok(())
}

/// Guard that holds an exclusive advisory lock on a file.
///
/// The lock is released when the guard is dropped.  Used to prevent
/// concurrent manifest modifications from corrupting state.
pub struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    /// Acquire an exclusive lock on a `.lock` file next to `path`.
    ///
    /// Blocks until the lock is available.
    pub fn acquire(path: &Path) -> std::io::Result<Self> {
        let lock_path = path.with_extension("toml.lock");
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        file.lock_exclusive()?;
        Ok(Self { _file: file })
    }
}

/// Read a TOML file, or `T::default()` when it does not exist.
pub(crate) fn load_toml<T: DeserializeOwned + Default>(path: &Path) -> color_eyre::Result<T> {
    if path.exists() {
        let contents = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&contents)?)
    } else {
        Ok(T::default())
    }
}

/// Write `value` to `path` as TOML, creating the parent directory.
pub(crate) fn save_toml<T: Serialize>(path: &Path, value: &T) -> color_eyre::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(path, &toml::to_string_pretty(value)?)?;
    Ok(())
}

/// A TOML state file at a fixed path that reads as the default when it
/// does not exist.
pub(crate) trait TomlFile: Serialize + DeserializeOwned + Default {
    /// Path to the file.
    fn path() -> PathBuf;

    /// Load from disk, returning defaults if the file does not exist.
    fn load() -> color_eyre::Result<Self> {
        load_toml(&Self::path())
    }

    /// Load from disk while holding an exclusive lock.
    ///
    /// The returned [`FileLock`] must be held until all modifications
    /// are saved.  Dropping it releases the lock.
    fn load_locked() -> color_eyre::Result<(Self, FileLock)> {
        let lock = FileLock::acquire(&Self::path())?;
        Ok((Self::load()?, lock))
    }

    /// Write back to disk atomically.
    fn save(&self) -> color_eyre::Result<()> {
        save_toml(&Self::path(), self)
    }
}

/// A manifest entry keyed by name.
pub(crate) trait Named {
    fn name(&self) -> &str;
}

/// Push `entry` unless an entry with its name exists. Returns `true` if added.
pub(crate) fn add_named<T: Named>(entries: &mut Vec<T>, entry: T) -> bool {
    if entries.iter().any(|e| e.name() == entry.name()) {
        return false;
    }
    entries.push(entry);
    true
}

/// Remove the entries called `name`. Returns `true` if one was present.
pub(crate) fn remove_named<T: Named>(entries: &mut Vec<T>, name: &str) -> bool {
    let before = entries.len();
    entries.retain(|e| e.name() != name);
    entries.len() < before
}

/// Merge `imported` into `entries`; an imported entry replaces one with the
/// same name and goes to the end.
pub(crate) fn merge_named<T: Named>(entries: &mut Vec<T>, imported: Vec<T>) {
    for entry in imported {
        remove_named(entries, entry.name());
        entries.push(entry);
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct ClientConfig {
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub caches: Vec<CacheConfig>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Defaults {
    #[serde(default = "default_parallel")]
    pub max_parallel_downloads: usize,

    /// Flake input name to override when using `--channel`
    /// (e.g., `"omarchy"`).
    pub channel_input: Option<String>,

    /// Base flake URL for channel switching
    /// (e.g., `"github:omacom/omarchy-nix-pkgs"`).
    /// The channel name is appended as `/{channel}`.
    pub channel_url: Option<String>,

    /// Base URL for downloading pre-built search indexes from CI.
    /// When set, `ekapkgs search update` and first-use index
    /// generation will try this URL before falling back to local
    /// nix evaluation.
    pub index_url: Option<String>,

    /// Which program evaluates the `nix` commands iets implements: `auto`
    /// (iets when it is on `PATH`), `iets` or `nix`. `EKAPKGS_EVALUATOR`
    /// overrides it.
    #[serde(default)]
    pub evaluator: ekapkgs_nix::iets::Evaluator,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            max_parallel_downloads: default_parallel(),
            channel_input: None,
            channel_url: None,
            index_url: None,
            evaluator: ekapkgs_nix::iets::Evaluator::default(),
        }
    }
}

fn default_parallel() -> usize {
    8
}

#[allow(dead_code)] // trust fields used by cert verification
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CacheConfig {
    /// Short name for the cache (e.g., "mycache").
    pub name: String,
    pub url: String,
    pub trusted_key: Option<String>,
    pub trust_root: Option<String>,
    /// Bearer token for pushing to this cache.
    pub token: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: u32,
    #[serde(default)]
    pub protocol: CacheProtocol,
}

fn default_priority() -> u32 {
    10
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CacheProtocol {
    #[default]
    Auto,
    Legacy,
    Grpc,
}

impl ClientConfig {
    fn path() -> PathBuf {
        crate::dirs::config_dir().join("config.toml")
    }

    pub fn load() -> color_eyre::Result<Self> {
        load_toml(&Self::path())
    }

    /// Write the config to `config.toml`.
    ///
    /// The file can hold push tokens, so it is written atomically with mode
    /// `0600`, also when it already existed with a looser mode. A symlinked
    /// `config.toml` stays a link: the file it points to is rewritten. A link
    /// into the Nix store, as home-manager makes, is an error, since that
    /// file is read-only and comes from the Nix configuration.
    pub fn save(&self) -> color_eyre::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, config_path: &Path) -> color_eyre::Result<()> {
        let target = resolve_symlinks(config_path)?;
        if target.starts_with(NIX_STORE) {
            return Err(color_eyre::eyre::eyre!(
                "{} is a link to {}, which Nix manages, so ekapkgs cannot change it; make the \
                 change in the Nix configuration that writes it",
                config_path.display(),
                target.display()
            ));
        }
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        atomic_write_private(&target, &toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Get the primary ekapkgs cache (first configured, or none).
    pub fn primary_cache(&self) -> Option<&CacheConfig> {
        self.caches
            .iter()
            .filter(|c| c.protocol != CacheProtocol::Legacy)
            .min_by_key(|c| c.priority)
    }

    /// Resolve a cache by name.
    pub fn resolve_cache(&self, name: &str) -> Option<&CacheConfig> {
        self.caches.iter().find(|c| c.name == name)
    }

    /// Resolve a cache by name (mutable).
    pub fn resolve_cache_mut(&mut self, name: &str) -> Option<&mut CacheConfig> {
        self.caches.iter_mut().find(|c| c.name == name)
    }

    /// Get the push token for a given cache URL.
    ///
    /// Checks `EKAPKGS_TOKEN` env var first, then falls back to the
    /// per-cache token in config.
    pub fn push_token(&self, url: &str) -> Option<String> {
        if let Ok(token) = std::env::var("EKAPKGS_TOKEN") {
            if !token.is_empty() {
                return Some(token);
            }
        }
        self.caches
            .iter()
            .find(|c| c.url == url)
            .and_then(|c| c.token.clone())
    }
}

pub(crate) fn default_manifest_version() -> u32 {
    1
}

pub(crate) fn default_flake() -> String {
    "nixpkgs".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // ClientConfig
    // -----------------------------------------------------------------------

    #[test]
    fn client_config_evaluator() {
        use ekapkgs_nix::iets::Evaluator;

        let config: ClientConfig = toml::from_str("").unwrap();
        assert_eq!(config.defaults.evaluator, Evaluator::Auto);

        let config: ClientConfig = toml::from_str("[defaults]\nevaluator = \"nix\"\n").unwrap();
        assert_eq!(config.defaults.evaluator, Evaluator::Nix);
        assert_eq!(config.defaults.max_parallel_downloads, 8);

        assert!(toml::from_str::<ClientConfig>("[defaults]\nevaluator = \"lix\"\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_write_tightens_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        atomic_write_private(&path, "token = \"secret\"\n").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "token = \"secret\"\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_through_a_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles/ekapkgs.toml");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("config.toml");
        // A relative link, through a second link.
        symlink("middle.toml", &link).unwrap();
        symlink("dotfiles/ekapkgs.toml", dir.path().join("middle.toml")).unwrap();

        let mut config = ClientConfig::default();
        config.defaults.max_parallel_downloads = 3;
        config.save_to(&link).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        let saved: ClientConfig = toml::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(saved.defaults.max_parallel_downloads, 3);
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_the_target_of_a_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("elsewhere/config.toml");
        let link = dir.path().join("config.toml");
        symlink(&real, &link).unwrap();

        ClientConfig::default().save_to(&link).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(real.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_a_link_into_the_nix_store() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config.toml");
        symlink(
            "/nix/store/00000000000000000000000000000000-config.toml",
            &link,
        )
        .unwrap();

        let err = ClientConfig::default().save_to(&link).unwrap_err();
        assert!(err.to_string().contains("which Nix manages"), "{err}");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn save_reports_a_symlink_loop() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();

        let err = ClientConfig::default().save_to(&a).unwrap_err();
        assert!(err.to_string().contains("too many levels"), "{err}");
    }

    #[test]
    fn client_config_round_trip_keeps_every_key() {
        let input = r#"
            [defaults]
            max_parallel_downloads = 4
            channel_input = "omarchy"
            channel_url = "github:omacom/omarchy-nix-pkgs"
            index_url = "https://index.example"
            evaluator = "nix"

            [[caches]]
            name = "main"
            url = "https://cache.example"
            trusted_key = "main:abc="
            token = "secret"
            priority = 5
            protocol = "grpc"

            [[caches]]
            name = "legacy"
            url = "https://legacy.example"
            protocol = "legacy"
        "#;
        let config: ClientConfig = toml::from_str(input).unwrap();
        let written = toml::to_string_pretty(&config).unwrap();
        let reread: ClientConfig = toml::from_str(&written).unwrap();

        let d = &reread.defaults;
        assert_eq!(d.max_parallel_downloads, 4);
        assert_eq!(d.channel_input.as_deref(), Some("omarchy"));
        assert_eq!(
            d.channel_url.as_deref(),
            Some("github:omacom/omarchy-nix-pkgs")
        );
        assert_eq!(d.index_url.as_deref(), Some("https://index.example"));
        assert_eq!(d.evaluator, ekapkgs_nix::iets::Evaluator::Nix);

        assert_eq!(reread.caches.len(), 2);
        let main = &reread.caches[0];
        assert_eq!(main.name, "main");
        assert_eq!(main.trusted_key.as_deref(), Some("main:abc="));
        assert_eq!(main.trust_root, None);
        assert_eq!(main.token.as_deref(), Some("secret"));
        assert_eq!(main.priority, 5);
        assert_eq!(main.protocol, CacheProtocol::Grpc);
        assert_eq!(reread.caches[1].priority, 10);
        assert_eq!(reread.caches[1].protocol, CacheProtocol::Legacy);

        // Writing it again gives the same file.
        assert_eq!(toml::to_string_pretty(&reread).unwrap(), written);
    }
}
