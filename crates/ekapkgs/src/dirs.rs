//! Per-user ekapkgs directories.
//!
//! Resolved through `directories::ProjectDirs` (XDG on Linux), falling back to
//! `$HOME/.config/ekapkgs` and `$HOME/.cache/ekapkgs`, or `/tmp/...` when
//! `$HOME` is unset.

use std::path::PathBuf;

fn project_dir(pick: fn(&directories::ProjectDirs) -> &std::path::Path, fallback: &str) -> PathBuf {
    directories::ProjectDirs::from("", "", "ekapkgs").map_or_else(
        || {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(fallback)
        },
        |d| pick(&d).to_path_buf(),
    )
}

/// `~/.config/ekapkgs` (not created).
pub fn config_dir() -> PathBuf {
    project_dir(directories::ProjectDirs::config_dir, ".config/ekapkgs")
}

/// `~/.cache/ekapkgs` (not created).
pub fn cache_dir() -> PathBuf {
    project_dir(directories::ProjectDirs::cache_dir, ".cache/ekapkgs")
}

/// `~/.cache/ekapkgs/indexes`, created if missing.
pub fn index_cache_dir() -> std::io::Result<PathBuf> {
    let dir = cache_dir().join("indexes");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
