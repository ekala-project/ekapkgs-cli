use std::path::Path;

use serde::Deserialize;

use crate::command::{NixCommand, NixError};
use crate::installable::Installable;

/// One entry of `nix build --json`, with or without `--dry-run`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum BuildOutput {
    /// A derivation installable: `{"drvPath": ..., "outputs": {...}}`.
    #[serde(rename_all = "camelCase")]
    Derivation {
        drv_path: String,
        outputs: std::collections::HashMap<String, String>,
    },
    /// A store path installable, e.g. `/nix/store/...-hello`, which nix
    /// reports as the bare path.
    Path(String),
}

impl BuildOutput {
    /// The store path of the `out` output, or the store path itself.
    pub fn out(&self) -> Option<&str> {
        match self {
            Self::Derivation { outputs, .. } => outputs.get("out").map(String::as_str),
            Self::Path(path) => Some(path),
        }
    }

    /// The store paths of all outputs.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        let (outputs, path) = match self {
            Self::Derivation { outputs, .. } => (Some(outputs), None),
            Self::Path(path) => (None, Some(path.as_str())),
        };
        outputs
            .into_iter()
            .flat_map(|o| o.values().map(String::as_str))
            .chain(path)
    }
}

/// Versioned wrapper for `nix derivation show` output (format version >= 4).
#[derive(Debug, Deserialize)]
pub struct DerivationShowOutput {
    pub derivations: std::collections::HashMap<String, DerivationInfo>,
    pub version: Option<u32>,
}

impl DerivationShowOutput {
    /// Sorted, deduplicated output paths of every derivation, as full store
    /// paths.
    pub fn output_paths(&self) -> Vec<String> {
        self.collect_outputs(|_| true)
    }

    /// Sorted, deduplicated output paths of the fixed-output derivations
    /// (outputs with a `hash` set): fetched sources such as tarballs, git
    /// checkouts and patches rather than build results.
    pub fn fod_paths(&self) -> Vec<String> {
        self.collect_outputs(|output| output.hash.is_some())
    }

    fn collect_outputs(&self, keep: impl Fn(&DerivationOutput) -> bool) -> Vec<String> {
        let mut paths: Vec<String> = self
            .derivations
            .values()
            .flat_map(|drv| drv.outputs.values())
            .filter(|output| keep(output))
            .filter_map(|output| output.path.as_deref())
            // New format uses bare hash-name; normalize to full store paths.
            .map(|path| {
                if path.starts_with("/nix/store/") {
                    path.to_owned()
                } else {
                    format!("/nix/store/{path}")
                }
            })
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }
}

/// Result of evaluating a derivation closure via `nix derivation show -r`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivationInfo {
    /// Derivation name (e.g., `hello-2.12.3`).
    #[serde(default)]
    pub name: Option<String>,
    /// Target system (e.g., `x86_64-linux`).
    #[serde(default)]
    pub system: Option<String>,
    /// Builder executable path.
    #[serde(default)]
    pub builder: Option<String>,
    /// Builder command-line arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Build environment variables.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    pub inputs: Option<DerivationInputs>,
    pub outputs: std::collections::HashMap<String, DerivationOutput>,
}

/// Input derivations and sources for a derivation.
#[derive(Debug, Deserialize)]
pub struct DerivationInputs {
    /// Input derivations: drv path → list of output names used.
    #[serde(default)]
    pub drvs: std::collections::HashMap<String, DerivationInputDrv>,
    /// Input source store paths.
    #[serde(default)]
    pub srcs: Vec<String>,
}

/// An input derivation entry from `nix derivation show`.
///
/// In format version 4+, each input drv maps to an object with an `outputs`
/// list. We also accept a bare list of strings for compatibility.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum DerivationInputDrv {
    /// Format v4+: `{ "outputs": ["out", "dev"] }`
    Structured { outputs: Vec<String> },
    /// Bare list: `["out", "dev"]`
    Bare(Vec<String>),
}

impl DerivationInputDrv {
    /// Get the output names regardless of format.
    pub fn outputs(&self) -> &[String] {
        match self {
            Self::Structured { outputs } | Self::Bare(outputs) => outputs,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivationOutput {
    pub path: Option<String>,
    /// If set, this is a fixed-output derivation (FOD).
    pub hash: Option<String>,
    pub hash_algo: Option<String>,
}

/// Whether a flake installable such as `.#foo.bar` evaluates to a derivation.
///
/// Evaluates `<installable>.type`, which forces the value no further than
/// `nix eval <installable> --apply '_: null'` does and builds nothing. It
/// needs no `--apply`, so iets evaluates it.
pub fn is_derivation(installable: &str) -> bool {
    NixCommand::new(&["eval"])
        .arg("--raw")
        .arg(format!("{installable}.type"))
        .output()
        .is_ok_and(|output| output.stdout == b"derivation")
}

/// Build an installable and return the store paths of the outputs it built.
///
/// Calls `nix build <installable> --print-out-paths <extra>`. Unlike
/// `--json`, iets runs this natively. Like any `nix build` without
/// `--no-link`, it leaves a `result` link. The list is never empty.
pub fn build_out_paths(
    installable: &Installable,
    extra: &[String],
) -> Result<Vec<String>, NixError> {
    let output = NixCommand::new(&["build"])
        .arg(&installable.raw)
        .arg("--print-out-paths")
        .args(extra)
        .output()?;
    let paths: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if paths.is_empty() {
        return Err(NixError::Empty {
            context: format!("nix build {installable} printed no output paths"),
        });
    }
    Ok(paths)
}

/// Build an installable and return the store path of its `out` output.
///
/// Calls `nix build <installable> --json <extra>`; pass `--no-link` or
/// `--out-link <path>` in `extra`. Returns `None` when nix reports no
/// output, so callers can word that error themselves.
pub fn build_out(installable: &str, extra: &[&str]) -> Result<Option<String>, NixError> {
    let outputs: Vec<BuildOutput> = NixCommand::new(&["build"])
        .arg(installable)
        .arg("--json")
        .args(extra.iter().copied())
        .json()?;
    Ok(outputs
        .first()
        .and_then(BuildOutput::out)
        .map(str::to_owned))
}

/// Get the full derivation closure for an installable.
///
/// Calls `nix derivation show -r <installable>` and extracts all output
/// store paths from the derivation graph.
pub fn derivation_closure_paths(installable: &Installable) -> Result<Vec<String>, NixError> {
    closure_paths(installable, None)
}

/// [`derivation_closure_paths`], with the root flake locked by `lock_file`
/// instead of its own `flake.lock`.
///
/// Passes `--reference-lock-file`. Nix locks the flake again starting from
/// that file and would write the result over the flake's `flake.lock`, so
/// `--no-write-lock-file` is passed too.
pub fn derivation_closure_paths_with_lock(
    installable: &Installable,
    lock_file: &Path,
) -> Result<Vec<String>, NixError> {
    closure_paths(installable, Some(lock_file))
}

fn closure_paths(
    installable: &Installable,
    lock_file: Option<&Path>,
) -> Result<Vec<String>, NixError> {
    let mut cmd = NixCommand::new(&["derivation", "show"])
        .arg("-r")
        .arg(&installable.raw);
    if let Some(lock_file) = lock_file {
        cmd = cmd
            .arg("--reference-lock-file")
            .arg(lock_file.to_string_lossy())
            .arg("--no-write-lock-file");
    }
    let show: DerivationShowOutput = cmd.json()?;

    Ok(show.output_paths())
}

/// Get the output store paths of an installable, without any dependencies.
///
/// A bare store path (not a `.drv`) is returned as-is, since it is already an
/// output and need not be valid locally. Anything else is resolved with
/// `nix derivation show` (non-recursive), returning every output of the
/// installable's derivation.
pub fn output_paths(installable: &Installable) -> Result<Vec<String>, NixError> {
    if installable.raw.starts_with("/nix/store/") && !installable.raw.ends_with(".drv") {
        return Ok(vec![installable.raw.clone()]);
    }

    let show: DerivationShowOutput = NixCommand::new(&["derivation", "show"])
        .arg(&installable.raw)
        .json()?;

    Ok(show.output_paths())
}

/// Get the raw derivation graph JSON for an installable.
///
/// Returns the full output of `nix derivation show -r` as bytes.
pub fn derivation_graph_json(installable: &Installable) -> Result<Vec<u8>, NixError> {
    let output = NixCommand::new(&["derivation", "show"])
        .arg("-r")
        .arg(&installable.raw)
        .output()?;
    Ok(output.stdout)
}

/// Load a single derivation's metadata via `nix derivation show <drv_path>`.
///
/// Returns the `DerivationInfo` for the requested derivation. The drv_path
/// should be a `/nix/store/…*.drv` path.
pub fn show_derivation(drv_path: &str) -> Result<DerivationInfo, NixError> {
    let show: DerivationShowOutput = NixCommand::new(&["derivation", "show"])
        .arg(drv_path)
        .json()?;

    show.derivations
        .into_values()
        .next()
        .ok_or(NixError::Empty {
            context: format!("nix derivation show returned no derivations for {drv_path}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_output_of_a_derivation() {
        let outputs: Vec<BuildOutput> = serde_json::from_str(
            r#"[{"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a","dev":"/nix/store/a-dev"}}]"#,
        )
        .unwrap();
        assert_eq!(outputs[0].out(), Some("/nix/store/a"));
        let mut paths: Vec<&str> = outputs[0].paths().collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/nix/store/a", "/nix/store/a-dev"]);
    }

    #[test]
    fn build_output_of_a_derivation_without_out() {
        let outputs: Vec<BuildOutput> = serde_json::from_str(
            r#"[{"drvPath":"/nix/store/a.drv","outputs":{"bin":"/nix/store/a-bin"}}]"#,
        )
        .unwrap();
        assert_eq!(outputs[0].out(), None);
        assert_eq!(outputs[0].paths().collect::<Vec<_>>(), ["/nix/store/a-bin"]);
    }

    #[test]
    fn show_output_and_fod_paths() {
        let show: DerivationShowOutput = serde_json::from_str(
            r#"{"version":4,"derivations":{
                "a.drv":{"outputs":{"out":{"path":"aaa-a"},"dev":{"path":"/nix/store/aaa-a-dev"}}},
                "src.drv":{"outputs":{"out":{"path":"sss-src","hash":"abc","hashAlgo":"sha256"}}},
                "ca.drv":{"outputs":{"out":{}}}
            }}"#,
        )
        .unwrap();
        assert_eq!(
            show.output_paths(),
            [
                "/nix/store/aaa-a",
                "/nix/store/aaa-a-dev",
                "/nix/store/sss-src"
            ]
        );
        assert_eq!(show.fod_paths(), ["/nix/store/sss-src"]);
    }

    #[test]
    fn build_output_of_a_store_path() {
        // `nix build /nix/store/...-a --json`
        let outputs: Vec<BuildOutput> = serde_json::from_str(r#"["/nix/store/a"]"#).unwrap();
        assert_eq!(outputs[0], BuildOutput::Path("/nix/store/a".to_owned()));
        assert_eq!(outputs[0].out(), Some("/nix/store/a"));
        assert_eq!(outputs[0].paths().collect::<Vec<_>>(), ["/nix/store/a"]);
    }
}
