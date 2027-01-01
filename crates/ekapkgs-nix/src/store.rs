use std::collections::HashMap;

use serde::Deserialize;

use crate::command::{NixCommand, NixError};
use crate::installable::Installable;

/// A single entry from `nix path-info --json`.
#[derive(Debug, Clone)]
pub struct PathInfoEntry {
    pub path: String,
    pub nar_size: u64,
    pub closure_size: u64,
    pub references: Vec<String>,
}

/// Metadata for one valid store path, as reported by `nix path-info --json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInfo {
    #[serde(default)]
    pub nar_hash: String,
    #[serde(default)]
    pub nar_size: u64,
    /// Only present when `-S`/`--closure-size` was passed.
    #[serde(default)]
    pub closure_size: u64,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub signatures: Vec<String>,
    #[serde(default)]
    pub deriver: Option<String>,
    #[serde(default)]
    pub ca: Option<String>,
}

/// Maximum number of store paths passed to one `nix path-info` call, to
/// stay well below the kernel's argv size limit.
const PATH_INFO_BATCH: usize = 2000;

/// Run `nix path-info --json [flags] <paths>` and return the valid paths.
///
/// Paths that are not valid in the local store are left out rather than
/// failing the call: nix reports them as `null` (map form, Nix >= 2.19) or
/// `"valid": false` (array form, older Nix) and exits 0. Large path lists
/// are split across several invocations.
pub fn path_info(
    paths: &[impl AsRef<str>],
    flags: &[&str],
) -> Result<HashMap<String, PathInfo>, NixError> {
    let mut infos = HashMap::with_capacity(paths.len());
    for batch in paths.chunks(PATH_INFO_BATCH) {
        let value: serde_json::Value = NixCommand::new(&["path-info"])
            .arg("--json")
            .args(flags.iter().copied())
            .args(batch.iter().map(AsRef::as_ref))
            .json()?;
        collect_path_infos(value, &mut infos)?;
    }
    Ok(infos)
}

/// Decode either shape of `nix path-info --json` output into `out`.
fn collect_path_infos(
    value: serde_json::Value,
    out: &mut HashMap<String, PathInfo>,
) -> Result<(), NixError> {
    let json_err = |source, value: &serde_json::Value| NixError::Json {
        source,
        output: value.to_string(),
    };
    match value {
        serde_json::Value::Object(map) => {
            for (path, info) in map {
                if info.is_null() {
                    continue;
                }
                let parsed =
                    serde_json::from_value(info.clone()).map_err(|e| json_err(e, &info))?;
                out.insert(path, parsed);
            }
        },
        serde_json::Value::Array(entries) => {
            for entry in entries {
                if entry.get("valid").and_then(serde_json::Value::as_bool) == Some(false) {
                    continue;
                }
                let Some(path) = entry.get("path").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let path = path.to_owned();
                let parsed =
                    serde_json::from_value(entry.clone()).map_err(|e| json_err(e, &entry))?;
                out.insert(path, parsed);
            }
        },
        other => {
            return Err(json_err(
                serde::de::Error::custom("expected a JSON object or array"),
                &other,
            ));
        },
    }
    Ok(())
}

/// Get path info with sizes for all paths in a closure.
///
/// Calls `nix path-info -rS --json <installable>`.
pub fn closure_path_info(installable: &Installable) -> Result<Vec<PathInfoEntry>, NixError> {
    Ok(path_info(&[installable.raw.as_str()], &["-r", "-S"])?
        .into_iter()
        .map(|(path, info)| PathInfoEntry {
            path,
            nar_size: info.nar_size,
            closure_size: info.closure_size,
            references: info.references,
        })
        .collect())
}

/// Query the local nix store for which paths exist.
///
/// Returns `(have, want)` — paths present locally and paths missing — in
/// the order given, using a single `nix path-info --json` call (per
/// [`PATH_INFO_BATCH`] paths).
pub fn partition_local(paths: &[String]) -> Result<(Vec<String>, Vec<String>), NixError> {
    if paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let valid = path_info(paths, &[])?;
    Ok(paths.iter().cloned().partition(|p| valid.contains_key(p)))
}

/// Import paths from a local binary cache directory into the nix store.
///
/// Passes the staged store paths to `nix copy --from file://<path> --stdin`
/// rather than using `--all`: nix lists a local binary cache by narinfo
/// filename alone, so `--all` reports every path as `<hash>-x` in its logs.
/// `--no-recursive` keeps nix from resolving references in the staging
/// cache, which only holds the paths missing locally.
pub fn import_from_local_cache(cache_dir: &std::path::Path) -> Result<(), NixError> {
    let paths = staged_store_paths(cache_dir).map_err(NixError::Io)?;
    if paths.is_empty() {
        return Ok(());
    }

    let url = format!("file://{}", cache_dir.display());
    let mut input = paths.join("\n");
    input.push('\n');

    NixCommand::new(&["copy"])
        .arg("--from")
        .arg(&url)
        .arg("--stdin")
        .arg("--no-recursive")
        .stream_with_stdin(input.as_bytes())?;

    Ok(())
}

/// Read the `StorePath` of every narinfo staged in a local binary cache.
fn staged_store_paths(cache_dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(cache_dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "narinfo") {
            let narinfo = std::fs::read_to_string(&path)?;
            if let Some(store_path) = narinfo_store_path(&narinfo) {
                paths.push(store_path.to_owned());
            }
        }
    }
    paths.sort();
    Ok(paths)
}

/// Extract the `StorePath:` field from narinfo text.
fn narinfo_store_path(narinfo: &str) -> Option<&str> {
    narinfo
        .lines()
        .find_map(|line| line.strip_prefix("StorePath:"))
        .map(str::trim)
}

/// Extract the hash portion from a store path.
///
/// Given `/nix/store/abc123-hello-1.0`, returns `abc123`.
pub fn store_path_hash(path: &str) -> Option<&str> {
    let basename = path.rsplit('/').next()?;
    basename.split('-').next()
}

/// Extract the hash portion of each store path, skipping malformed ones.
pub fn store_path_hashes(paths: &[impl AsRef<str>]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|p| store_path_hash(p.as_ref()).map(String::from))
        .collect()
}

/// Parse a package name and version from a store path.
///
/// Uses the same heuristic as Nix's `parseDrvName`: the version starts
/// at the first `-` followed by a digit. Returns `(name, version)` where
/// version may be empty if no version segment is found.
///
/// ```
/// # use ekapkgs_nix::store::parse_store_path_name;
/// assert_eq!(
///     parse_store_path_name("/nix/store/abc123-hello-2.10"),
///     ("hello", "2.10"),
/// );
/// assert_eq!(
///     parse_store_path_name("/nix/store/abc123-source"),
///     ("source", ""),
/// );
/// ```
pub fn parse_store_path_name(path: &str) -> (&str, &str) {
    let basename = path.rsplit('/').next().unwrap_or(path);

    // Strip the hash prefix: everything up to and including the first `-`.
    let Some((_, name_version)) = basename.split_once('-') else {
        return (basename, "");
    };

    // Find the version boundary: first `-` followed by a digit.
    let bytes = name_version.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'-' && bytes[i + 1].is_ascii_digit() {
            return (&name_version[..i], &name_version[i + 1..]);
        }
    }

    (name_version, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narinfo_store_path_parses_field() {
        let narinfo = "StorePath: /nix/store/abc123-hello-2.12.3\nURL: nar/abc.nar\n";
        assert_eq!(
            narinfo_store_path(narinfo),
            Some("/nix/store/abc123-hello-2.12.3")
        );
    }

    #[test]
    fn narinfo_store_path_missing() {
        assert_eq!(narinfo_store_path("URL: nar/abc.nar\n"), None);
    }

    #[test]
    fn parse_simple_package() {
        assert_eq!(
            parse_store_path_name("/nix/store/abc123-hello-2.10"),
            ("hello", "2.10"),
        );
    }

    #[test]
    fn parse_package_with_complex_version() {
        assert_eq!(
            parse_store_path_name("/nix/store/abc123-glibc-2.38-44"),
            ("glibc", "2.38-44"),
        );
    }

    #[test]
    fn parse_python_package() {
        assert_eq!(
            parse_store_path_name("/nix/store/abc123-python3.11-requests-2.31.0"),
            ("python3.11-requests", "2.31.0"),
        );
    }

    #[test]
    fn parse_no_version() {
        assert_eq!(
            parse_store_path_name("/nix/store/abc123-source"),
            ("source", ""),
        );
    }

    #[test]
    fn parse_bare_path() {
        assert_eq!(parse_store_path_name("abc123-hello-1.0"), ("hello", "1.0"));
    }

    #[test]
    fn path_infos_map_form_skips_invalid() {
        let value = serde_json::json!({
            "/nix/store/aaa-x": {"narHash": "sha256-x", "narSize": 5, "references": ["/nix/store/aaa-x"]},
            "/nix/store/bbb-y": null,
        });
        let mut out = HashMap::new();
        collect_path_infos(value, &mut out).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out["/nix/store/aaa-x"].nar_size, 5);
        assert_eq!(out["/nix/store/aaa-x"].nar_hash, "sha256-x");
    }

    #[test]
    fn path_infos_array_form_skips_invalid() {
        let value = serde_json::json!([
            {"path": "/nix/store/aaa-x", "valid": true, "narSize": 7},
            {"path": "/nix/store/bbb-y", "valid": false},
            {"path": "/nix/store/ccc-z", "narSize": 9},
        ]);
        let mut out = HashMap::new();
        collect_path_infos(value, &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out["/nix/store/aaa-x"].nar_size, 7);
        assert_eq!(out["/nix/store/ccc-z"].nar_size, 9);
    }

    #[test]
    fn store_path_hashes_extracts_hashes() {
        let paths = ["/nix/store/aaa-x", "/nix/store/bbb-y"];
        assert_eq!(store_path_hashes(&paths), vec!["aaa", "bbb"]);
    }

    #[test]
    fn store_hash_extraction() {
        assert_eq!(
            store_path_hash("/nix/store/abc123-hello-1.0"),
            Some("abc123"),
        );
    }
}
