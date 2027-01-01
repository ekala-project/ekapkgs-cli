//! `system packages`: the imperative system package profile.

use std::collections::HashSet;
use std::process::{Command, Stdio};

use ekapkgs_nix::NixCommand;

use crate::cli::SystemPackagesCommand;
use crate::commands::packages;
use crate::config::TomlFile;
use crate::manifest::{
    PackageEntry, SystemPackages, SystemScope, provenance_caller, provenance_timestamp,
};

/// Nix profile for imperatively-installed system packages.
const PACKAGES_PROFILE: &str = "/nix/var/nix/profiles/ekapkgs-system-packages";

// ---------------------------------------------------------------------------
// Packages
// ---------------------------------------------------------------------------

pub(super) fn cmd_packages(command: SystemPackagesCommand) -> color_eyre::Result<()> {
    match command {
        SystemPackagesCommand::Add { packages, flake } => {
            cmd_packages_add(&packages, flake.as_deref())
        },
        SystemPackagesCommand::Remove { packages } => cmd_packages_remove(&packages),
        SystemPackagesCommand::Present { packages } => packages::present::<SystemScope>(&packages),
        SystemPackagesCommand::Missing { packages } => packages::missing::<SystemScope>(&packages),
        SystemPackagesCommand::List { json, provenance } => {
            packages::list::<SystemScope>(json, provenance, &packages::SYSTEM)
        },
        SystemPackagesCommand::Export { output } => {
            packages::export::<SystemScope>(output.as_deref())
        },
        SystemPackagesCommand::Import { file, merge } => cmd_packages_import(&file, merge),
    }
}

fn cmd_packages_add(packages: &[String], flake_override: Option<&str>) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = SystemPackages::load_locked()?;
    let mut index = crate::store_path_index::StorePathIndex::load()?;
    let mut added = 0u32;

    let effective_flake = flake_override
        .map(str::to_owned)
        .unwrap_or_else(|| manifest.flake.clone());

    for name in packages {
        if manifest.contains(name) {
            tracing::warn!("{name} is already in the manifest, skipping");
            continue;
        }

        // Validate the package name against the search index.
        crate::package_validate::validate_package_name(name, &effective_flake)?;

        let entry = PackageEntry {
            name: name.clone(),
            flake: flake_override.map(str::to_owned),
            added_at: Some(provenance_timestamp()),
            added_by: Some(provenance_caller()),
        };
        let installable = manifest.resolve_installable(&entry);

        // System packages still use nix profile install (requires sudo),
        // but we validate first and cache the result.
        tracing::info!("Installing {installable}...");
        crate::process::run_checked(
            &mut profile_install_command([installable.as_str()]),
            "failed to run nix profile install",
            |code| format!("Failed to install {installable} (exit {code})"),
        )?;

        // Cache in the store path index for next time. The store path is
        // read back from the profile rather than evaluating the installable
        // a second time.
        if let Some(store_path) = profile_out_path(PACKAGES_PROFILE, name) {
            index.add_from_build_output(name, &store_path);
            let _ = index.save();
        }

        manifest.add(entry);
        manifest.save()?;
        added += 1;
    }

    if added > 0 {
        println!(
            "Added {added} package(s) to {}",
            SystemPackages::path().display()
        );
    }

    Ok(())
}

fn cmd_packages_remove(packages: &[String]) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = SystemPackages::load_locked()?;
    let mut removed = 0u32;

    for name in packages {
        if !manifest.remove(name) {
            tracing::warn!("{name} is not in the manifest, skipping");
            continue;
        }

        tracing::info!("Removing {name} from profile...");
        let status = Command::new("sudo")
            .arg("nix")
            .arg("profile")
            .arg("remove")
            .arg("--profile")
            .arg(PACKAGES_PROFILE)
            .arg(name)
            .status();

        match status {
            Ok(s) if !s.success() => {
                tracing::warn!("Failed to remove {name} from nix profile");
            },
            Err(e) => {
                tracing::warn!("Failed to remove {name} from nix profile: {e}");
            },
            _ => {},
        }

        removed += 1;
    }

    manifest.save()?;

    if removed > 0 {
        println!("Removed {removed} package(s)");
    }

    Ok(())
}

fn cmd_packages_import(file: &str, merge: bool) -> color_eyre::Result<()> {
    let (old_manifest, _lock) = SystemPackages::load_locked()?;
    let manifest = packages::read_import(file, &old_manifest, merge)?;

    // Remove packages from the nix profile that are in the old manifest
    // but absent from the new one.
    let new_names: HashSet<&str> = manifest.packages.iter().map(|p| p.name.as_str()).collect();
    for old_entry in &old_manifest.packages {
        if !new_names.contains(old_entry.name.as_str()) {
            tracing::info!("Removing {} from profile...", old_entry.name);
            let _ = Command::new("sudo")
                .args(["nix", "profile", "remove", "--profile", PACKAGES_PROFILE])
                .arg(&old_entry.name)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    manifest.save()?;

    // Sync the nix profile: install all packages from the manifest, in one
    // `nix profile install` when that works.
    let installables: Vec<String> = manifest
        .packages
        .iter()
        .map(|entry| manifest.resolve_installable(entry))
        .collect();
    for installable in &installables {
        tracing::info!("Installing {installable}...");
    }
    let batch_ok = !installables.is_empty()
        && profile_install_command(installables.iter().map(String::as_str))
            .status()
            .is_ok_and(|s| s.success());

    let installed = if batch_ok {
        installables.len()
    } else {
        if installables.len() > 1 {
            tracing::warn!("Installing the packages together failed, installing one at a time...");
        }
        // One at a time, so one bad package doesn't stop the rest.
        let mut installed = 0;
        for (entry, installable) in manifest.packages.iter().zip(&installables) {
            if installables.len() > 1 {
                tracing::info!("Installing {installable}...");
            }
            match profile_install_command([installable.as_str()]).status() {
                Ok(s) if s.success() => installed += 1,
                Ok(_) => tracing::warn!("Failed to install {}", entry.name),
                Err(e) => tracing::warn!("Failed to install {}: {e}", entry.name),
            }
        }
        installed
    };

    println!(
        "Imported {} package(s) ({installed} installed to profile)",
        manifest.packages.len()
    );

    Ok(())
}

/// `sudo nix profile install --profile PACKAGES_PROFILE <installables>`.
fn profile_install_command<'a>(installables: impl IntoIterator<Item = &'a str>) -> Command {
    let mut cmd = Command::new("sudo");
    cmd.args(["nix", "profile", "install", "--profile", PACKAGES_PROFILE])
        .args(installables);
    cmd
}

/// The `out` store path of the element installed as `name` in `profile`,
/// read from `nix profile list --json`.
fn profile_out_path(profile: &str, name: &str) -> Option<String> {
    let list: serde_json::Value = NixCommand::new(&["profile", "list", "--json"])
        .arg("--profile")
        .arg(profile)
        .json()
        .ok()?;
    profile_element_out_path(&list, name)
}

/// [`profile_out_path`] on parsed `nix profile list --json` output. Elements
/// are keyed by name (manifest version 3) or listed with their attribute
/// path (older versions).
fn profile_element_out_path(list: &serde_json::Value, name: &str) -> Option<String> {
    let attr_suffix = format!(".{name}");
    let has_attr = |element: &&serde_json::Value| {
        element["attrPath"]
            .as_str()
            .is_some_and(|attr| attr == name || attr.ends_with(&attr_suffix))
    };
    let element = match &list["elements"] {
        serde_json::Value::Object(elements) => elements
            .get(name)
            .or_else(|| elements.values().find(has_attr)),
        serde_json::Value::Array(elements) => elements.iter().find(has_attr),
        _ => None,
    }?;
    // Every output of a package is named after `out` with a suffix (`-man`,
    // `-dev`, ...), so `out` has the shortest name.
    element["storePaths"]
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .min_by_key(|path| path.len())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_out_path_picks_the_out_output() {
        let v3 = serde_json::json!({
            "elements": {
                "kubectl": {
                    "attrPath": "legacyPackages.x86_64-linux.kubectl",
                    "storePaths": [
                        "/nix/store/an4433aczpgp09mh3kn76ndgvbs4c3qk-kubectl-1.37.2-man",
                        "/nix/store/rw40hnm76sz6nyzgvmzq1zv09xjq5yyd-kubectl-1.37.2"
                    ]
                }
            },
            "version": 3
        });
        assert_eq!(
            profile_element_out_path(&v3, "kubectl").as_deref(),
            Some("/nix/store/rw40hnm76sz6nyzgvmzq1zv09xjq5yyd-kubectl-1.37.2")
        );
        assert_eq!(profile_element_out_path(&v3, "hello"), None);

        let v2 = serde_json::json!({
            "elements": [{
                "attrPath": "legacyPackages.x86_64-linux.hello",
                "storePaths": ["/nix/store/rw40hnm76sz6nyzgvmzq1zv09xjq5yyd-hello-2.12"]
            }],
            "version": 2
        });
        assert_eq!(
            profile_element_out_path(&v2, "hello").as_deref(),
            Some("/nix/store/rw40hnm76sz6nyzgvmzq1zv09xjq5yyd-hello-2.12")
        );
    }
}
