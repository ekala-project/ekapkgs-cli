//! Rendering flake dev shells (`nix print-dev-env`) into sourceable env
//! scripts, and the fingerprint that decides when they are stale.

use ekapkgs_nix::NixCommand;

use crate::env_manifest::{ENV_MANIFEST_NAME, EnvFlakeEntry, EnvManifest};

/// Compute a fingerprint from mtimes of manifest, flake.nix, and flake.lock.
pub(super) fn compute_fingerprint(dir: &std::path::Path) -> String {
    let mut hasher = blake3::Hasher::new();

    for name in &[ENV_MANIFEST_NAME, "flake.nix", "flake.lock"] {
        let path = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let dur = mtime
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                hasher.update(&dur.as_nanos().to_le_bytes());
            }
        }
    }

    let h = hasher.finalize();
    h.to_hex().as_str()[..32].to_owned()
}

fn current_system() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64-linux"
    }
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64-linux"
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        "x86_64-linux"
    }
}

/// The installable for a flake entry's dev shell:
/// `{ref}[?rev={rev}]#devShells.{system}.{devshell}`.
pub(super) fn flake_devshell_installable(flake_entry: &EnvFlakeEntry) -> String {
    let mut flake_ref = flake_entry.ref_.clone();
    if let Some(rev) = &flake_entry.rev {
        // Append ?rev= if not already present.
        if !flake_ref.contains('?') {
            flake_ref.push_str(&format!("?rev={rev}"));
        }
    }

    format!(
        "{flake_ref}#devShells.{}.{}",
        current_system(),
        flake_entry.devshell
    )
}

// ---------------------------------------------------------------------------
// Dev shell rendering (nix print-dev-env)
// ---------------------------------------------------------------------------

/// Parsed output from `nix print-dev-env --json`.
#[derive(Debug, serde::Deserialize)]
struct PrintDevEnvOutput {
    #[serde(default)]
    variables: std::collections::HashMap<String, DevEnvVar>,
    #[serde(default, rename = "bashFunctions")]
    bash_functions: std::collections::HashMap<String, DevEnvFunc>,
}

#[derive(Debug, serde::Deserialize)]
struct DevEnvVar {
    #[serde(rename = "type")]
    type_: String,
    #[serde(default)]
    value: serde_json::Value,
}

#[derive(Debug, serde::Deserialize)]
struct DevEnvFunc {
    #[serde(default)]
    text: String,
}

/// Variables that must not be overwritten by the rendered env script.
const SKIP_VARIABLES: &[&str] = &[
    // User session
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "DBUS_SESSION_BUS_ADDRESS",
    "GPG_AGENT_INFO",
    "TMPDIR",
    "TMP",
    "TEMP",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    // Bash internals
    "BASH",
    "BASHOPTS",
    "BASH_VERSION",
    "BASH_VERSINFO",
    "SHELLOPTS",
    "IFS",
    "LINENO",
    "MACHTYPE",
    "HOSTTYPE",
    "OSTYPE",
    "OPTERR",
    "UID",
    "EUID",
    "PPID",
    "RANDOM",
    "SECONDS",
    "COLUMNS",
    "LINES",
    // Nix build internals
    "NIX_BUILD_TOP",
    "NIX_STORE",
    "NIX_LOG_FD",
    "NIX_BUILD_CORES",
    "NIX_ATTRS_JSON_FILE",
    "NIX_ATTRS_SH_FILE",
];

/// Render dev shell environment scripts for all flake entries in the manifest.
///
/// Runs `nix print-dev-env --json` for each flake, merges the results, and
/// writes shell-specific sourceable scripts to the env cache directory.
pub(super) fn render_dev_env(
    manifest: &EnvManifest,
    dir: &std::path::Path,
) -> color_eyre::Result<()> {
    if manifest.flakes.is_empty() {
        return Ok(());
    }

    let env_dir = EnvManifest::env_dir_path(dir)?;
    let profile = EnvManifest::profile_path(dir)?;
    let profile_bin = profile.join("bin");

    // Collect environments from all flake entries.
    let mut merged_vars: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new(); // name → (type, value_string)
    let mut merged_path_parts: Vec<String> = Vec::new();
    let mut merged_functions: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    let skip: std::collections::HashSet<&str> = SKIP_VARIABLES.iter().copied().collect();

    for flake_entry in &manifest.flakes {
        let installable = flake_devshell_installable(flake_entry);

        tracing::info!("Rendering dev shell for {installable}...");

        let mut cmd = NixCommand::new(&["print-dev-env", "--json"]);
        for (name, value) in &flake_entry.inputs {
            cmd = cmd.arg("--override-input").arg(name).arg(value);
        }
        cmd = cmd.arg(&installable);

        let output: PrintDevEnvOutput = cmd.json()?;

        // Merge variables.
        for (name, var) in output.variables {
            if skip.contains(name.as_str()) {
                continue;
            }
            let val_str = match &var.value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            if name == "PATH" {
                // Collect PATH parts for merging.
                for p in val_str.split(':') {
                    if !p.is_empty() && !merged_path_parts.contains(&p.to_owned()) {
                        merged_path_parts.push(p.to_owned());
                    }
                }
            } else if var.type_ == "exported" || var.type_ == "var" {
                merged_vars.insert(name, (var.type_.clone(), val_str));
            }
        }

        // Merge functions.
        for (name, func) in output.bash_functions {
            merged_functions.insert(name, func.text);
        }
    }

    // Prepend profile bin if it exists (for packages alongside flakes).
    if profile_bin.is_dir() {
        let bin_str = profile_bin.to_string_lossy().into_owned();
        if !merged_path_parts.contains(&bin_str) {
            merged_path_parts.insert(0, bin_str);
        }
    }

    // Write bash/zsh script.
    let mut bash_lines: Vec<String> = Vec::new();
    bash_lines.push("# Generated by ekapkgs env — do not edit".to_owned());
    bash_lines.push(String::new());

    // Export variables.
    for (name, (type_, value)) in &merged_vars {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        if type_ == "exported" {
            bash_lines.push(format!("export {name}=\"{escaped}\""));
        } else {
            bash_lines.push(format!("{name}=\"{escaped}\""));
        }
    }

    // PATH with user's original PATH appended.
    if !merged_path_parts.is_empty() {
        let dev_path = merged_path_parts.join(":");
        bash_lines.push(format!("export PATH=\"{dev_path}:${{PATH}}\""));
    }

    bash_lines.push("export IN_NIX_SHELL=impure".to_owned());
    bash_lines.push(String::new());

    // Bash functions.
    for (name, body) in &merged_functions {
        bash_lines.push(format!("{name}() {body}"));
    }

    let bash_content = bash_lines.join("\n");
    std::fs::write(env_dir.join("env.bash"), &bash_content)?;
    std::fs::write(env_dir.join("env.zsh"), &bash_content)?;

    // Write fish script.
    let mut fish_lines: Vec<String> = Vec::new();
    fish_lines.push("# Generated by ekapkgs env — do not edit".to_owned());
    fish_lines.push(String::new());

    for (name, (type_, value)) in &merged_vars {
        let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
        if type_ == "exported" {
            fish_lines.push(format!("set -gx {name} '{escaped}'"));
        } else {
            fish_lines.push(format!("set -g {name} '{escaped}'"));
        }
    }

    if !merged_path_parts.is_empty() {
        let parts: Vec<String> = merged_path_parts.iter().map(|p| format!("'{p}'")).collect();
        fish_lines.push(format!("set -gx PATH {} $PATH", parts.join(" ")));
    }

    fish_lines.push("set -gx IN_NIX_SHELL impure".to_owned());

    let fish_content = fish_lines.join("\n");
    std::fs::write(env_dir.join("env.fish"), &fish_content)?;

    // Write fingerprint for staleness checks.
    let fp = compute_fingerprint(dir);
    std::fs::write(env_dir.join("env.fingerprint"), &fp)?;

    Ok(())
}

/// Check if the rendered env scripts are fresh (fingerprint matches).
fn is_env_fresh(dir: &std::path::Path) -> bool {
    let Ok(env_dir) = EnvManifest::env_dir_path(dir) else {
        return false;
    };
    let fp_file = env_dir.join("env.fingerprint");
    let current_fp = compute_fingerprint(dir);
    match std::fs::read_to_string(&fp_file) {
        Ok(stored) => stored.trim() == current_fp,
        Err(_) => false,
    }
}

/// Get the path to a rendered env script if it exists and is fresh.
pub(super) fn fresh_env_script(dir: &std::path::Path, shell: &str) -> Option<std::path::PathBuf> {
    if !is_env_fresh(dir) {
        return None;
    }
    let env_dir = EnvManifest::env_dir_path(dir).ok()?;
    let script = env_dir.join(format!("env.{shell}"));
    if script.exists() { Some(script) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_manifest::{EnvManifest, EnvPackageEntry};

    #[test]
    fn fingerprint_stable_for_same_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = EnvManifest::default();
        manifest.save_to(dir.path()).unwrap();

        let fp1 = compute_fingerprint(dir.path());
        let fp2 = compute_fingerprint(dir.path());
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn fingerprint_changes_on_manifest_edit() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut manifest = EnvManifest::default();
        manifest.save_to(dir.path()).unwrap();

        let fp1 = compute_fingerprint(dir.path());

        // Wait briefly so mtime differs.
        std::thread::sleep(std::time::Duration::from_millis(50));

        manifest.add(EnvPackageEntry {
            name: "jq".into(),
            flake: None,
        });
        manifest.save_to(dir.path()).unwrap();

        let fp2 = compute_fingerprint(dir.path());
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn fingerprint_changes_on_flake_nix_creation() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = EnvManifest::default();
        manifest.save_to(dir.path()).unwrap();

        let fp1 = compute_fingerprint(dir.path());

        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(dir.path().join("flake.nix"), "{ }").unwrap();

        let fp2 = compute_fingerprint(dir.path());
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn fingerprint_changes_on_flake_lock_update() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = EnvManifest::default();
        manifest.save_to(dir.path()).unwrap();
        std::fs::write(dir.path().join("flake.lock"), "{}").unwrap();

        let fp1 = compute_fingerprint(dir.path());

        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(dir.path().join("flake.lock"), "{\"version\": 2}").unwrap();

        let fp2 = compute_fingerprint(dir.path());
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn fingerprint_ignores_unrelated_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = EnvManifest::default();
        manifest.save_to(dir.path()).unwrap();

        let fp1 = compute_fingerprint(dir.path());

        std::fs::write(dir.path().join("README.md"), "hello").unwrap();

        let fp2 = compute_fingerprint(dir.path());
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn fingerprint_handles_missing_manifest() {
        let dir = tempfile::TempDir::new().unwrap();
        // No manifest at all — should still produce a stable fingerprint.
        let fp1 = compute_fingerprint(dir.path());
        let fp2 = compute_fingerprint(dir.path());
        assert_eq!(fp1, fp2);
    }
}
