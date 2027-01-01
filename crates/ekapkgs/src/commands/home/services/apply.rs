//! Installing the manifest's services as systemd user units and
//! reconciling the running units with them.

use std::collections::{HashMap, HashSet};

use ekapkgs_nix::NixCommand;
use ekapkgs_nix::eval::BuildOutput;
use yansi::Paint;

use super::generate::{build_services_nix_expr, generate_direct_unit_file};
use crate::commands::home::home_dir;
use crate::config::TomlFile;
use crate::manifest::{HomeServiceEntry, HomeServices};
use crate::systemd_user::{self, owned_by};

// --- Build & activate ---

/// Managed unit file marker prefix. Unit files installed by ekapkgs contain
/// a comment on the first line so we can distinguish them from user-created ones.
const MANAGED_MARKER: &str = "# ekapkgs-managed";

/// Directory for user systemd unit files.
pub(super) fn user_unit_dir() -> color_eyre::Result<std::path::PathBuf> {
    let home = home_dir()?;
    let dir = home.join(".config/systemd/user");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Unit file suffixes that ekapkgs manages.
const MANAGED_UNIT_SUFFIXES: &[&str] = &[".service", ".socket", ".timer"];

/// Check whether a file name has a managed unit suffix.
fn is_managed_unit_file(name: &str) -> bool {
    MANAGED_UNIT_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// Strip the unit suffix from a file name, returning the base name.
pub(super) fn strip_unit_suffix(name: &str) -> &str {
    for suffix in MANAGED_UNIT_SUFFIXES {
        if let Some(base) = name.strip_suffix(suffix) {
            return base;
        }
    }
    name
}

/// List the ekapkgs-managed unit files currently installed, as
/// `(file name, logical service name)` pairs.
///
/// A single logical service (what appears in the TOML manifest) may own
/// multiple unit files (e.g. `gpg-agent.service`, `gpg-agent.socket`,
/// `gpg-agent-ssh.socket`). Every managed unit file starts with the
/// `# ekapkgs-managed` marker, optionally followed by ` service=<name>`;
/// without it the service is the file's base name.
pub(super) fn managed_unit_files() -> color_eyre::Result<Vec<(String, String)>> {
    let dir = user_unit_dir()?;
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(files);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_managed_unit_file(&name) {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Some(rest) = contents.strip_prefix(MANAGED_MARKER) else {
            continue;
        };
        let first_line = rest.lines().next().unwrap_or("");
        let svc_name = first_line.trim().strip_prefix("service=").map_or_else(
            || strip_unit_suffix(&name).to_owned(),
            |s| s.trim().to_owned(),
        );
        files.push((name, svc_name));
    }
    Ok(files)
}

pub(super) fn cmd_services_apply_quiet(
    dry_run: bool,
    silent: bool,
    resolved: &HashMap<String, String>,
) -> color_eyre::Result<()> {
    let manifest = HomeServices::load()?;
    let enabled: Vec<_> = manifest.services.iter().filter(|s| s.enable).collect();

    // Determine what's currently installed
    let existing_unit_files = managed_unit_files()?;
    let currently_installed: HashSet<&str> = existing_unit_files
        .iter()
        .map(|(_, svc)| svc.as_str())
        .collect();
    let desired: HashSet<&str> = enabled.iter().map(|s| s.name.as_str()).collect();

    let to_add: Vec<&str> = desired
        .iter()
        .filter(|n| !currently_installed.contains(*n))
        .copied()
        .collect();
    let to_remove: Vec<&str> = currently_installed
        .iter()
        .filter(|n| !desired.contains(*n))
        .copied()
        .collect();
    let to_update: Vec<&str> = desired
        .iter()
        .filter(|n| currently_installed.contains(*n))
        .copied()
        .collect();

    if enabled.is_empty() && to_remove.is_empty() {
        if !silent {
            println!("No services to apply.");
        }
        return Ok(());
    }

    if dry_run {
        for name in &to_add {
            println!("  {} {name} (new)", "+".bold());
        }
        for name in &to_update {
            println!("  {} {name} (update)", "~".bold());
        }
        for name in &to_remove {
            println!("  {} {name} (remove)", "-".bold());
        }
        if to_add.is_empty() && to_update.is_empty() && to_remove.is_empty() {
            println!("No changes.");
        }
        return Ok(());
    }

    // Phase 1: Stop and remove services that are no longer desired.
    // We need to remove all managed unit files that belong to these logical
    // services, including .socket and .timer companions.
    let unit_dir = user_unit_dir()?;
    for name in &to_remove {
        tracing::info!("Stopping {name}...");
        // Stop and disable all unit types for this service
        for suffix in MANAGED_UNIT_SUFFIXES {
            let unit = format!("{name}{suffix}");
            systemd_user::run(&["stop", &unit]);
            systemd_user::run(&["disable", &unit]);
        }
        // Remove all managed unit files belonging to this logical service.
        // This includes files like `{name}.service`, `{name}.socket`,
        // `{name}-ssh.socket`, etc.
        for (file_name, _) in &existing_unit_files {
            if owned_by(strip_unit_suffix(file_name), name) {
                let unit_path = unit_dir.join(file_name);
                if unit_path.exists() {
                    systemd_user::run(&["stop", file_name]);
                    systemd_user::run(&["disable", file_name]);
                    std::fs::remove_file(&unit_path)?;
                }
            }
        }
        if !silent {
            println!("  Removed {}", name.bold());
        }
    }

    // Phase 2: Build/generate unit files for enabled services.
    //
    // Two strategies:
    //   (a) Direct: services that have `command` in their config get a
    //       systemd unit file generated directly — no Nix needed.
    //   (b) Nix builder: services without `command` go through the flake's
    //       `services/default.nix` infrastructure for full Nix evaluation.
    //
    // Both paths produce unit files in a temporary directory that Phase 3
    // installs into ~/.config/systemd/user/.
    if !enabled.is_empty() {
        let (direct_services, nix_services): (Vec<&HomeServiceEntry>, Vec<&HomeServiceEntry>) =
            enabled
                .iter()
                .partition(|e| e.config.get("command").and_then(|v| v.as_str()).is_some());

        let tmp_dir = tempfile::TempDir::new()?;
        let built_dir = tmp_dir.path();

        // (a) Generate unit files directly for services with `command`.
        for entry in &direct_services {
            let unit_contents = generate_direct_unit_file(entry, &manifest.flake, resolved)?;
            let unit_path = built_dir.join(format!("{}.service", entry.name));
            std::fs::write(&unit_path, unit_contents)?;
        }

        // (b) Build via Nix for services that need the builder infra.
        if !nix_services.is_empty() {
            let nix_expr = build_services_nix_expr(&manifest)?;

            let spinner = ekapkgs_ui::progress::spinner("Building service unit files...");
            let builds = NixCommand::new(&["build"])
                .arg("--no-link")
                .arg("--json")
                .arg("--impure")
                .arg("--expr")
                .arg(&nix_expr)
                .json::<Vec<BuildOutput>>();
            spinner.finish_and_clear();

            let store_path = builds?
                .first()
                .and_then(BuildOutput::out)
                .map(str::to_owned)
                .ok_or_else(|| color_eyre::eyre::eyre!("nix build produced no output"))?;

            // Copy Nix-built unit files into the temp dir alongside direct ones.
            for fs_entry in std::fs::read_dir(&store_path)?.flatten() {
                let file_name = fs_entry.file_name().to_string_lossy().into_owned();
                if is_managed_unit_file(&file_name) {
                    std::fs::copy(fs_entry.path(), built_dir.join(&file_name))?;
                }
            }
        }

        // Phase 3: Install unit files from the temp dir.
        for fs_entry in std::fs::read_dir(built_dir)?.flatten() {
            let file_name = fs_entry.file_name().to_string_lossy().into_owned();
            if !is_managed_unit_file(&file_name) {
                continue;
            }

            let base = strip_unit_suffix(&file_name);
            let owning_service = desired
                .iter()
                .find(|&&svc| owned_by(base, svc))
                .copied()
                .unwrap_or(base);

            let unit_contents = std::fs::read_to_string(fs_entry.path())?;
            let marked_contents =
                format!("{MANAGED_MARKER} service={owning_service}\n{unit_contents}");

            let dest = unit_dir.join(&file_name);
            let is_new = !dest.exists();
            std::fs::write(&dest, marked_contents)?;

            if !silent {
                if is_new {
                    println!("  Installed {}", file_name.bold());
                } else {
                    println!("  Updated {}", file_name.bold());
                }
            }
        }

        // Remove stale managed unit files no longer produced by the build.
        for (file_name, _) in &existing_unit_files {
            let base = strip_unit_suffix(file_name);
            let belongs_to_desired = desired.iter().any(|&svc| owned_by(base, svc));
            if belongs_to_desired {
                let new_path = built_dir.join(file_name);
                if !new_path.exists() {
                    let unit_path = unit_dir.join(file_name);
                    if unit_path.exists() {
                        systemd_user::run(&["stop", file_name]);
                        systemd_user::run(&["disable", file_name]);
                        std::fs::remove_file(&unit_path)?;
                        if !silent {
                            println!("  Removed stale {}", file_name.bold());
                        }
                    }
                }
            }
        }

        // Phase 4: Reload and (re)start
        tracing::info!("Reloading systemd user daemon...");
        systemd_user::run(&["daemon-reload"]);

        let mut failed_services: Vec<String> = Vec::new();
        for entry in &enabled {
            let unit_name = format!("{}.service", entry.name);

            systemd_user::run(&["enable", &unit_name]);

            // Also enable/start any companion socket/timer units.
            for suffix in &[".socket", ".timer"] {
                let companion = format!("{}{suffix}", entry.name);
                if built_dir.join(&companion).exists() {
                    systemd_user::run(&["enable", &companion]);
                    systemd_user::run(&["restart", &companion]);
                }
            }

            if systemd_user::run(&["restart", &unit_name]) {
                tracing::info!("Started {}", entry.name);
            } else {
                failed_services.push(entry.name.clone());
            }
        }

        if !failed_services.is_empty() {
            eprintln!("Services applied with {} error(s):", failed_services.len());
            for name in &failed_services {
                eprintln!(
                    "  {name} failed to start — check logs with `ekapkgs home services logs \
                     {name}`"
                );
            }
            return Err(color_eyre::eyre::eyre!(
                "{} service(s) failed to start",
                failed_services.len()
            ));
        }
    } else if !to_remove.is_empty() {
        // Only removals — still need daemon-reload
        systemd_user::run(&["daemon-reload"]);
    }

    if !silent {
        println!("Services applied.");
    }
    Ok(())
}

/// Convenience wrapper — non-silent apply used by add/remove/enable/disable.
pub(super) fn cmd_services_apply(dry_run: bool) -> color_eyre::Result<()> {
    cmd_services_apply_quiet(dry_run, false, &HashMap::new())
}
