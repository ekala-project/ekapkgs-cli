use ekapkgs_nix::NixCommand;
use yansi::Paint;

use crate::cli::{EnvCommand, EnvHookShell};
use crate::config::TomlFile;
use crate::env_manifest::{
    ENV_MANIFEST_NAME, EnvFlakeEntry, EnvManifest, EnvPackageEntry, TrustedEnvs,
};

mod render;
pub(super) mod services;

use render::{compute_fingerprint, flake_devshell_installable, fresh_env_script, render_dev_env};
use services::{cmd_services, discover_env_services};

pub fn execute(command: EnvCommand) -> color_eyre::Result<()> {
    match command {
        EnvCommand::Init { flake } => cmd_init(&flake),
        EnvCommand::Add { packages, flake } => cmd_add(&packages, flake.as_deref()),
        EnvCommand::Remove { packages } => cmd_remove(&packages),
        EnvCommand::FlakeAdd {
            ref_,
            devshell,
            rev,
            override_inputs,
        } => cmd_flake_add(&ref_, &devshell, rev.as_deref(), &override_inputs),
        EnvCommand::FlakeRemove { ref_ } => cmd_flake_remove(&ref_),
        EnvCommand::FlakePin { ref_, rev } => cmd_flake_pin(&ref_, rev.as_deref()),
        EnvCommand::Services { command } => cmd_services(command),
        EnvCommand::List { json, services } => cmd_list(json, services),
        EnvCommand::Status { json } => cmd_status(json),
        EnvCommand::Clean => cmd_clean(),
        EnvCommand::Reload => cmd_reload(),
        EnvCommand::Allow => cmd_allow(),
        EnvCommand::Disallow => cmd_disallow(),
        EnvCommand::Hook { shell } => {
            cmd_hook(shell);
            Ok(())
        },
        EnvCommand::ProfileBin { dir } => cmd_profile_bin(&dir),
        EnvCommand::IsTrusted { dir } => cmd_is_trusted(&dir),
        EnvCommand::Fingerprint { dir } => {
            cmd_fingerprint(&dir);
            Ok(())
        },
        EnvCommand::ReloadHook { dir } => cmd_reload_hook(&dir),
        EnvCommand::HasDevshell { dir, shell } => cmd_has_devshell(&dir, shell),
        EnvCommand::RenderEnv { dir, shell } => cmd_render_env(&dir, shell),
    }
}

fn cwd() -> color_eyre::Result<std::path::PathBuf> {
    std::env::current_dir()
        .map_err(|e| color_eyre::eyre::eyre!("failed to determine current directory: {e}"))
}

fn cmd_init(flake: &str) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let path = dir.join(ENV_MANIFEST_NAME);

    if path.exists() {
        return Err(color_eyre::eyre::eyre!(
            "{ENV_MANIFEST_NAME} already exists in {}",
            dir.display()
        ));
    }

    let manifest = EnvManifest {
        flake: flake.to_owned(),
        ..EnvManifest::default()
    };
    manifest.save_to(&dir)?;

    println!("Created {}", path.display());
    println!(
        "{}",
        "Add packages with `ekapkgs env add` or flakes with `ekapkgs env flake-add`".dim()
    );

    Ok(())
}

fn cmd_add(packages: &[String], flake_override: Option<&str>) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let (mut manifest, _lock) = EnvManifest::load_from_locked(&dir)?;
    let profile = EnvManifest::profile_path(&dir)?;
    let profile_str = profile.to_string_lossy();
    let mut added = 0u32;

    for name in packages {
        if manifest.packages.iter().any(|p| p.name == *name) {
            tracing::warn!("{name} is already in the manifest, skipping");
            continue;
        }

        let entry = EnvPackageEntry {
            name: name.clone(),
            flake: flake_override.map(str::to_owned),
        };
        let installable = manifest.resolve_installable(&entry);

        // Install to the nix profile first — only record in the manifest
        // after the profile mutation succeeds.
        tracing::info!("Installing {installable}...");
        NixCommand::new(&["profile", "install"])
            .arg("--profile")
            .arg(profile_str.as_ref())
            .arg(&installable)
            .stream()?;

        manifest.add(entry);
        manifest.save_to(&dir)?;
        added += 1;
    }

    if added > 0 {
        println!("Added {added} package(s) to {ENV_MANIFEST_NAME}");
    }

    Ok(())
}

fn cmd_remove(packages: &[String]) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let (mut manifest, _lock) = EnvManifest::load_from_locked(&dir)?;
    let profile = EnvManifest::profile_path(&dir)?;
    let profile_str = profile.to_string_lossy();
    let mut removed = 0u32;

    for name in packages {
        if !manifest.remove(name) {
            tracing::warn!("{name} is not in the manifest, skipping");
            continue;
        }

        tracing::info!("Removing {name} from profile...");
        if let Err(e) = NixCommand::new(&["profile", "remove"])
            .arg("--profile")
            .arg(profile_str.as_ref())
            .arg(name)
            .stream()
        {
            tracing::warn!("Failed to remove {name} from nix profile: {e}");
        }

        removed += 1;
    }

    manifest.save_to(&dir)?;

    if removed > 0 {
        println!("Removed {removed} package(s)");
    }

    Ok(())
}

fn cmd_flake_add(
    ref_: &str,
    devshell: &str,
    rev: Option<&str>,
    override_inputs: &[String],
) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let (mut manifest, _lock) = EnvManifest::load_from_locked(&dir)?;

    let inputs: std::collections::HashMap<String, String> = override_inputs
        .iter()
        .filter_map(|s| {
            let (k, v) = s.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect();

    let entry = EnvFlakeEntry {
        ref_: ref_.to_owned(),
        devshell: devshell.to_owned(),
        rev: rev.map(str::to_owned),
        inputs,
    };

    if !manifest.add_flake(entry) {
        println!("Flake {ref_} is already in the manifest");
        return Ok(());
    }

    manifest.save_to(&dir)?;
    println!("Added flake {ref_} to {ENV_MANIFEST_NAME}");
    println!(
        "{}",
        "Run `ekapkgs env reload` to build, then `ekapkgs env allow` to trust.".dim()
    );

    Ok(())
}

fn cmd_flake_remove(ref_: &str) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let (mut manifest, _lock) = EnvManifest::load_from_locked(&dir)?;

    if !manifest.remove_flake(ref_) {
        tracing::warn!("Flake {ref_} is not in the manifest");
        return Ok(());
    }

    manifest.save_to(&dir)?;
    println!("Removed flake {ref_} from {ENV_MANIFEST_NAME}");

    Ok(())
}

fn cmd_flake_pin(ref_: &str, rev: Option<&str>) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let (mut manifest, _lock) = EnvManifest::load_from_locked(&dir)?;

    let Some(entry) = manifest.flakes.iter_mut().find(|f| f.ref_ == ref_) else {
        return Err(color_eyre::eyre::eyre!(
            "Flake {ref_} is not in the manifest"
        ));
    };

    let pin_rev = match rev {
        Some(r) => r.to_owned(),
        None => {
            // Resolve the current revision via `nix flake metadata`.
            let meta: serde_json::Value = NixCommand::new(&["flake", "metadata", "--json"])
                .arg(ref_)
                .json()?;
            meta["revision"]
                .as_str()
                .or_else(|| meta["locked"]["rev"].as_str())
                .ok_or_else(|| color_eyre::eyre::eyre!("Could not resolve revision for {ref_}"))?
                .to_owned()
        },
    };

    entry.rev = Some(pin_rev.clone());
    manifest.save_to(&dir)?;
    println!("Pinned {ref_} to {pin_rev}");

    Ok(())
}

fn cmd_list(json_output: bool, show_services: bool) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let manifest = EnvManifest::load_from(&dir)?;

    if json_output {
        if show_services {
            let services = discover_env_services();
            let result = serde_json::json!({
                "manifest": manifest,
                "services": services,
            });
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
        return Ok(());
    }

    let has_packages = !manifest.packages.is_empty();
    let has_flakes = !manifest.flakes.is_empty();

    if !has_packages && !has_flakes {
        println!("No packages or flakes in this environment.");
        println!(
            "{}",
            "Use `ekapkgs env add` or `ekapkgs env flake-add` to add one.".dim()
        );
        return Ok(());
    }

    if has_flakes {
        println!("{}:", "Flakes".bold());
        for entry in &manifest.flakes {
            let mut desc = format!("  {} ", entry.ref_.bold());
            if entry.devshell != "default" {
                desc.push_str(&format!("devshell={} ", entry.devshell));
            }
            if let Some(rev) = &entry.rev {
                let short = if rev.len() > 8 { &rev[..8] } else { rev };
                desc.push_str(&format!("{}", format!("(pinned {short})").dim()));
            }
            if !entry.inputs.is_empty() {
                for (k, v) in &entry.inputs {
                    desc.push_str(&format!(" {}", format!("{k}={v}").dim()));
                }
            }
            println!("{desc}");
        }
    }

    if has_packages {
        if has_flakes {
            println!();
        }
        println!("{}:", "Packages".bold());
        for entry in &manifest.packages {
            let flake_display = entry.flake.as_deref().unwrap_or(&manifest.flake);
            println!(
                "  {} {}",
                entry.name.bold(),
                format!("({flake_display})").dim()
            );
        }
    }

    if show_services {
        let services = discover_env_services();
        if !services.is_empty() {
            println!();
            println!("{}:", "Services".bold());
            for svc in &services {
                let status = svc["status"].as_str().unwrap_or("unknown");
                let name = svc["name"].as_str().unwrap_or("unknown");
                println!("  {} {}", name.bold(), format!("({status})").dim());
            }
        }
    }

    let total = manifest.flakes.len() + manifest.packages.len();
    println!("\n{total} entry(ies)");

    Ok(())
}

fn cmd_clean() -> color_eyre::Result<()> {
    let dir = cwd()?;
    let mut cleaned = 0u32;

    // Remove cached profile and env scripts.
    if let Ok(env_dir) = EnvManifest::env_dir_path(&dir) {
        if env_dir.exists() {
            std::fs::remove_dir_all(&env_dir)?;
            println!("Removed cache: {}", env_dir.display());
            cleaned += 1;
        }
    }

    // Remove .dev/ directory if present (dev shell data).
    let dev_dir = dir.join(".dev");
    if dev_dir.exists() {
        std::fs::remove_dir_all(&dev_dir)?;
        println!("Removed .dev/");
        cleaned += 1;
    }

    if cleaned == 0 {
        println!("Nothing to clean.");
    } else {
        println!(
            "{}",
            "Run `ekapkgs env reload` to rebuild the environment.".dim()
        );
    }

    Ok(())
}

fn cmd_status(json_output: bool) -> color_eyre::Result<()> {
    let dir = cwd()?;
    let manifest_path = dir.join(ENV_MANIFEST_NAME);

    // Check if $EKAPKGS_ENV is set (shell hook active).
    let active_env = std::env::var("EKAPKGS_ENV").ok();
    let has_manifest = manifest_path.exists();

    if json_output {
        let manifest = if has_manifest {
            Some(EnvManifest::load_from(&dir)?)
        } else {
            None
        };
        let trusted = TrustedEnvs::load()?;
        let is_trusted = has_manifest && trusted.is_trusted(&dir);

        let status = serde_json::json!({
            "active": active_env.is_some(),
            "active_dir": active_env,
            "manifest": has_manifest,
            "manifest_path": if has_manifest { Some(manifest_path.to_string_lossy().into_owned()) } else { None },
            "trusted": is_trusted,
            "packages": manifest.as_ref().map(|m| m.packages.len()).unwrap_or(0),
            "flakes": manifest.as_ref().map(|m| m.flakes.len()).unwrap_or(0),
        });
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    if !has_manifest && active_env.is_none() {
        println!("{}: no", "Active".bold());
        println!(
            "{}",
            "No environment in this directory. Use `ekapkgs env init` to create one.".dim()
        );
        return Ok(());
    }

    if let Some(ref env_dir) = active_env {
        println!("{}: {}", "Active".bold(), "yes".bold());
        println!("{}: {env_dir}", "Directory".dim());
    } else {
        println!("{}: no (shell hook not active)", "Active".bold());
    }

    if has_manifest {
        let manifest = EnvManifest::load_from(&dir)?;
        let trusted = TrustedEnvs::load()?;
        let is_trusted = trusted.is_trusted(&dir);

        println!("{}: {}", "Manifest".dim(), manifest_path.display());
        println!(
            "{}: {}",
            "Trusted".dim(),
            if is_trusted { "yes" } else { "no" }
        );
        println!("{}: {}", "Packages".dim(), manifest.packages.len());
        println!("{}: {}", "Flakes".dim(), manifest.flakes.len());
    }

    Ok(())
}

impl EnvHookShell {
    /// The shell's name, as used in rendered env script file names.
    fn as_str(self) -> &'static str {
        match self {
            EnvHookShell::Bash => "bash",
            EnvHookShell::Zsh => "zsh",
            EnvHookShell::Fish => "fish",
        }
    }
}

fn cmd_hook(shell: EnvHookShell) {
    match shell {
        EnvHookShell::Bash => print!("{}", bash_hook()),
        EnvHookShell::Zsh => print!("{}", zsh_hook()),
        EnvHookShell::Fish => print!("{}", fish_hook()),
    }
}

fn cmd_allow() -> color_eyre::Result<()> {
    let dir = cwd()?;
    let manifest_path = dir.join(ENV_MANIFEST_NAME);

    if !manifest_path.exists() {
        return Err(color_eyre::eyre::eyre!(
            "No {ENV_MANIFEST_NAME} found in {}",
            dir.display()
        ));
    }

    let mut trusted = TrustedEnvs::load()?;
    trusted.allow(&dir)?;
    trusted.save()?;

    println!("Allowed {}", dir.canonicalize().unwrap_or(dir).display());

    Ok(())
}

fn cmd_disallow() -> color_eyre::Result<()> {
    let dir = cwd()?;

    let mut trusted = TrustedEnvs::load()?;
    trusted.disallow(&dir);
    trusted.save()?;

    println!("Disallowed {}", dir.canonicalize().unwrap_or(dir).display());

    Ok(())
}

fn cmd_profile_bin(dir: &str) -> color_eyre::Result<()> {
    let dir_path = std::path::Path::new(dir);

    // Only return the profile bin if the environment is trusted.
    let trusted = TrustedEnvs::load()?;
    if !trusted.is_trusted(dir_path) {
        return Ok(());
    }

    let profile = EnvManifest::profile_path(dir_path)?;
    let bin = profile.join("bin");
    if bin.is_dir() {
        println!("{}", bin.display());
    }
    Ok(())
}

fn cmd_is_trusted(dir: &str) -> color_eyre::Result<()> {
    let dir_path = std::path::Path::new(dir);
    let trusted = TrustedEnvs::load()?;
    if trusted.is_trusted(dir_path) {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

fn cmd_reload() -> color_eyre::Result<()> {
    let dir = cwd()?;
    let manifest = EnvManifest::load_from(&dir)?;
    let profile = EnvManifest::profile_path(&dir)?;
    let profile_str = profile.to_string_lossy();

    sync_profile_from_manifest(&manifest, &profile_str, &dir)?;

    // If the manifest has flakes, render the dev shell environment scripts.
    if !manifest.flakes.is_empty() {
        tracing::info!("Rendering dev shell environment...");
        render_dev_env(&manifest, &dir)?;
    }

    // Re-allow so the trust hash is up to date.
    let mut trusted = TrustedEnvs::load()?;
    trusted.allow(&dir)?;
    trusted.save()?;

    println!("Environment reloaded");
    Ok(())
}

fn cmd_fingerprint(dir: &str) {
    let dir_path = std::path::Path::new(dir);
    println!("{}", compute_fingerprint(dir_path));
}

fn cmd_reload_hook(dir: &str) -> color_eyre::Result<()> {
    let dir_path = std::path::Path::new(dir);

    let trusted = TrustedEnvs::load()?;
    if !trusted.is_trusted(dir_path) {
        return Ok(());
    }

    let manifest = EnvManifest::load_from(dir_path)?;
    let profile = EnvManifest::profile_path(dir_path)?;
    let profile_str = profile.to_string_lossy();

    sync_profile_from_manifest(&manifest, &profile_str, dir_path)?;

    let bin = profile.join("bin");
    if bin.is_dir() {
        println!("{}", bin.display());
    }
    Ok(())
}

fn cmd_has_devshell(dir: &str, shell: crate::cli::EnvHookShell) -> color_eyre::Result<()> {
    let dir_path = std::path::Path::new(dir);

    // Must be trusted.
    let trusted = TrustedEnvs::load()?;
    if !trusted.is_trusted(dir_path) {
        std::process::exit(1);
    }

    // Must have flakes in manifest.
    let manifest = EnvManifest::load_from(dir_path)?;
    if manifest.flakes.is_empty() {
        std::process::exit(1);
    }

    if let Some(script) = fresh_env_script(dir_path, shell.as_str()) {
        println!("{}", script.display());
        Ok(())
    } else {
        std::process::exit(1);
    }
}

fn cmd_render_env(dir: &str, shell: crate::cli::EnvHookShell) -> color_eyre::Result<()> {
    let dir_path = std::path::Path::new(dir);

    let trusted = TrustedEnvs::load()?;
    if !trusted.is_trusted(dir_path) {
        return Err(color_eyre::eyre::eyre!("Directory is not trusted"));
    }

    let manifest = EnvManifest::load_from(dir_path)?;
    if manifest.flakes.is_empty() {
        return Err(color_eyre::eyre::eyre!("No flakes in manifest"));
    }

    // Build the profile first (for packages).
    let profile = EnvManifest::profile_path(dir_path)?;
    let profile_str = profile.to_string_lossy();
    sync_profile_from_manifest(&manifest, &profile_str, dir_path)?;

    // Render the dev shell env scripts.
    render_dev_env(&manifest, dir_path)?;

    let env_dir = EnvManifest::env_dir_path(dir_path)?;
    let script = env_dir.join(format!("env.{}", shell.as_str()));
    println!("{}", script.display());
    Ok(())
}

/// Build the profile from manifest packages and flake dev shells.
///
/// Removes the existing profile first so stale entries from packages or
/// flakes that were removed from the manifest don't accumulate.
#[allow(clippy::unnecessary_wraps)]
fn sync_profile_from_manifest(
    manifest: &EnvManifest,
    profile_str: &str,
    _dir: &std::path::Path,
) -> color_eyre::Result<()> {
    // Remove the existing profile so we start fresh.  This ensures
    // packages/flakes removed from the manifest are also removed from
    // the profile rather than accumulating as stale entries.
    let profile_path = std::path::Path::new(profile_str);
    if profile_path.exists() {
        let _ = std::fs::remove_file(profile_path);
    }
    // Also remove the profile lock file that nix creates alongside it.
    let lock_path = profile_path.with_extension("lock");
    if lock_path.exists() {
        let _ = std::fs::remove_file(&lock_path);
    }

    let profile_install = || {
        NixCommand::new(&["profile", "install"])
            .arg("--profile")
            .arg(profile_str)
    };

    // What to install: each flake dev shell, then each package. An entry
    // with input overrides needs its own `nix profile install`; the rest
    // go into a single one.
    let mut batch: Vec<(String, String)> = Vec::new(); // (installable, failure warning)
    for flake_entry in &manifest.flakes {
        let installable = flake_devshell_installable(flake_entry);
        tracing::info!("Installing flake dev shell {installable}...");
        let warning = format!("Failed to install flake {}", flake_entry.ref_);

        if flake_entry.inputs.is_empty() {
            batch.push((installable, warning));
            continue;
        }

        // Apply input overrides.
        let mut cmd = profile_install();
        for (name, value) in &flake_entry.inputs {
            cmd = cmd.arg("--override-input").arg(name).arg(value);
        }
        if let Err(e) = cmd.arg(&installable).stream() {
            tracing::warn!("{warning}: {e}");
        }
    }

    for entry in &manifest.packages {
        let installable = manifest.resolve_installable(entry);
        tracing::info!("Installing {installable}...");
        batch.push((installable, format!("Failed to install {}", entry.name)));
    }

    install_batch(&batch, profile_install);

    Ok(())
}

/// Install `(installable, failure warning)` pairs with one command from
/// `install`. If that fails, install them one at a time so one bad entry
/// doesn't stop the rest, warning about each that fails.
fn install_batch(batch: &[(String, String)], install: impl Fn() -> NixCommand) {
    if batch.is_empty() {
        return;
    }
    if batch.len() > 1 {
        let all = install().args(batch.iter().map(|(installable, _)| installable.as_str()));
        if all.stream().is_ok() {
            return;
        }
        tracing::warn!("Installing the environment together failed, installing one at a time...");
    }
    for (installable, warning) in batch {
        if batch.len() > 1 {
            tracing::info!("Installing {installable}...");
        }
        if let Err(e) = install().arg(installable).stream() {
            tracing::warn!("{warning}: {e}");
        }
    }
}

fn bash_hook() -> &'static str {
    include_str!("hook.bash")
}

fn zsh_hook() -> &'static str {
    include_str!("hook.zsh")
}

fn fish_hook() -> &'static str {
    include_str!("hook.fish")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_manifest::ENV_MANIFEST_NAME;

    #[test]
    fn hook_output_contains_manifest_name() {
        let bash = bash_hook();
        assert!(bash.contains(ENV_MANIFEST_NAME));
        let zsh = zsh_hook();
        assert!(zsh.contains(ENV_MANIFEST_NAME));
        let fish = fish_hook();
        assert!(fish.contains(ENV_MANIFEST_NAME));
    }

    #[test]
    fn hook_bash_does_not_fork_for_paths() {
        let bash = bash_hook();
        assert!(!bash.contains("$(dirname"), "bash hook forks dirname");
        assert!(!bash.contains("$(pwd)"), "bash hook forks pwd");
        let fish = fish_hook();
        assert!(!fish.contains("(dirname"), "fish hook forks dirname");
    }

    #[test]
    fn hook_bash_contains_fingerprint_check() {
        let bash = bash_hook();
        assert!(bash.contains("_fingerprint"));
        assert!(bash.contains("_EKAPKGS_ENV_FINGERPRINT"));
    }

    #[test]
    fn hook_zsh_contains_trust_check() {
        let zsh = zsh_hook();
        assert!(zsh.contains("_is-trusted"));
        assert!(zsh.contains("ekapkgs env allow"));
    }

    #[test]
    fn hook_fish_contains_deactivate() {
        let fish = fish_hook();
        assert!(fish.contains("_ekapkgs_env_deactivate"));
        assert!(fish.contains("_EKAPKGS_ENV_PATH_BACKUP"));
    }
}
