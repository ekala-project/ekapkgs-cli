//! `home packages`: the imperative home package profile.

use yansi::Paint;

use crate::cli::HomePackagesCommand;
use crate::commands::packages;
use crate::config::TomlFile;
use crate::manifest::{
    HomePackages, HomeScope, PackageEntry, provenance_caller, provenance_timestamp,
};

/// Profile path for imperatively-installed packages (relative to `$HOME`).
const PACKAGES_PROFILE: &str = ".ekapkgs-packages";

// ---------------------------------------------------------------------------
// Packages
// ---------------------------------------------------------------------------

pub(super) fn cmd_packages(command: HomePackagesCommand) -> color_eyre::Result<()> {
    match command {
        HomePackagesCommand::Add { packages, flake } => {
            cmd_packages_add(&packages, flake.as_deref())
        },
        HomePackagesCommand::Remove { packages } => cmd_packages_remove(&packages),
        HomePackagesCommand::Present { packages } => packages::present::<HomeScope>(&packages),
        HomePackagesCommand::Missing { packages } => packages::missing::<HomeScope>(&packages),
        HomePackagesCommand::List { json, provenance } => {
            packages::list::<HomeScope>(json, provenance, &packages::HOME)
        },
        HomePackagesCommand::Export { output } => packages::export::<HomeScope>(output.as_deref()),
        HomePackagesCommand::Import { file, merge } => cmd_packages_import(&file, merge),
    }
}

fn packages_dir() -> color_eyre::Result<std::path::PathBuf> {
    let home = std::env::var("HOME")
        .map_err(|_| color_eyre::eyre::eyre!("HOME environment variable not set"))?;
    Ok(std::path::PathBuf::from(home).join(PACKAGES_PROFILE))
}

fn cmd_packages_add(packages: &[String], flake_override: Option<&str>) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomePackages::load_locked()?;
    let packages_dir = packages_dir()?;
    let mut index = crate::store_path_index::StorePathIndex::load()?;
    let mut added = 0u32;
    let mut index_changed = false;

    let effective_flake = flake_override
        .map(str::to_owned)
        .unwrap_or_else(|| manifest.flake.clone());

    let mut result = Ok(());
    for name in packages {
        if manifest.contains(name) {
            tracing::warn!("{name} is already in the manifest, skipping");
            continue;
        }
        match add_package(
            &mut manifest,
            &mut index,
            &packages_dir,
            name,
            flake_override,
            &effective_flake,
        ) {
            Ok(from_index) => {
                added += 1;
                index_changed |= !from_index;
            },
            Err(e) => {
                result = Err(e);
                break;
            },
        }
    }

    // Once per run rather than per package: each schedule spawns three
    // processes. Packages added before a failure still get both.
    if index_changed {
        let _ = index.save();
    }
    if added > 0 {
        let _ = crate::background_apply::schedule_home_apply();
    }
    result?;

    if added > 0 {
        println!(
            "Added {added} package(s) to {}",
            HomePackages::path().display()
        );

        // Hint about PATH on first use.
        let profile_bin = format!("{}/bin", packages_dir.display());
        if let Ok(path) = std::env::var("PATH") {
            if !path.contains(&profile_bin) {
                println!(
                    "\n{}",
                    format!(
                        "Hint: add {profile_bin} to your PATH to use these packages:\n  export \
                         PATH=\"$HOME/{PACKAGES_PROFILE}/bin:$PATH\""
                    )
                    .dim()
                );
            }
        }
    }

    Ok(())
}

/// Install one package into the packages directory and record it in the
/// manifest. Returns `true` when the store path came from the index.
fn add_package(
    manifest: &mut HomePackages,
    index: &mut crate::store_path_index::StorePathIndex,
    packages_dir: &std::path::Path,
    name: &str,
    flake_override: Option<&str>,
    effective_flake: &str,
) -> color_eyre::Result<bool> {
    // Validate the package name against the search index.
    crate::package_validate::validate_package_name(name, effective_flake)?;

    let entry = PackageEntry {
        name: name.to_owned(),
        flake: flake_override.map(str::to_owned),
        added_at: Some(provenance_timestamp()),
        added_by: Some(provenance_caller()),
    };

    // Fast path: check the store path index.
    if let Some(idx_entry) = index.lookup(name) {
        if crate::store_path_index::StorePathIndex::path_exists_locally(&idx_entry.store_path) {
            // Sub-millisecond: create symlinks directly.
            tracing::info!("Installing {name} (cached)...");
            crate::symlink_dir::create_package_symlinks(packages_dir, &idx_entry.store_path)?;
            manifest.add(entry);
            manifest.save()?;
            return Ok(true);
        }
    }

    // Slow path: resolve via nix build.
    let installable = manifest.resolve_installable(&entry);
    tracing::info!("Installing {installable}...");
    let store_path = ekapkgs_nix::eval::build_out(&installable, &["--no-link"])?
        .ok_or_else(|| color_eyre::eyre::eyre!("nix build produced no output for {installable}"))?;

    // Create symlinks from the resolved store path.
    crate::symlink_dir::create_package_symlinks(packages_dir, &store_path)?;

    // Cache the mapping for next time.
    index.add_from_build_output(name, &store_path);

    manifest.add(entry);
    manifest.save()?;
    Ok(false)
}

fn cmd_packages_remove(packages: &[String]) -> color_eyre::Result<()> {
    let (mut manifest, _lock) = HomePackages::load_locked()?;
    let packages_dir = packages_dir()?;
    let index = crate::store_path_index::StorePathIndex::load()?;
    let mut removed = 0u32;

    for name in packages {
        if !manifest.remove(name) {
            tracing::warn!("{name} is not in the manifest, skipping");
            continue;
        }

        // Remove symlinks from the packages directory (instant).
        if let Some(idx_entry) = index.lookup(name) {
            let _ =
                crate::symlink_dir::remove_package_symlinks(&packages_dir, &idx_entry.store_path);
        }

        removed += 1;
    }

    manifest.save()?;

    if removed > 0 {
        // Reconcile the symlink directory so that any symlinks missed by
        // the targeted removal (e.g. when the store path index is stale
        // or empty) are cleaned up.
        let remaining: Vec<String> = manifest.packages.iter().map(|p| p.name.clone()).collect();
        let _ = crate::symlink_dir::rebuild_symlink_dir(&packages_dir, &index, &remaining);

        println!("Removed {removed} package(s)");

        // Schedule debounced background apply.
        let _ = crate::background_apply::schedule_home_apply();
    }

    Ok(())
}

fn cmd_packages_import(file: &str, merge: bool) -> color_eyre::Result<()> {
    let (old_manifest, _lock) = HomePackages::load_locked()?;
    let packages_dir = packages_dir()?;
    let mut index = crate::store_path_index::StorePathIndex::load()?;
    let manifest = packages::read_import(file, &old_manifest, merge)?;
    manifest.save()?;

    // Build and symlink each package, reusing the same fast/slow path
    // as `packages add`.
    let mut installed = 0u32;
    for entry in &manifest.packages {
        let name = &entry.name;

        // Fast path: check the store path index.
        if let Some(idx_entry) = index.lookup(name) {
            if crate::store_path_index::StorePathIndex::path_exists_locally(&idx_entry.store_path) {
                tracing::info!("Installing {name} (cached)...");
                let _ = crate::symlink_dir::create_package_symlinks(
                    &packages_dir,
                    &idx_entry.store_path,
                );
                installed += 1;
                continue;
            }
        }

        // Slow path: resolve via nix build.
        let installable = manifest.resolve_installable(entry);
        tracing::info!("Installing {installable}...");

        match ekapkgs_nix::eval::build_out(&installable, &["--no-link"]) {
            Ok(Some(store_path)) => {
                let _ = crate::symlink_dir::create_package_symlinks(&packages_dir, &store_path);
                index.add_from_build_output(name, &store_path);
                installed += 1;
            },
            Ok(None) => {},
            Err(e) => tracing::warn!("Failed to install {name}: {e}"),
        }
    }

    let _ = index.save();

    // Reconcile to remove symlinks for packages no longer in the manifest.
    let names: Vec<String> = manifest.packages.iter().map(|p| p.name.clone()).collect();
    let _ = crate::symlink_dir::rebuild_symlink_dir(&packages_dir, &index, &names);

    println!(
        "Imported {} package(s) ({installed} resolved)",
        manifest.packages.len()
    );

    // Schedule debounced background apply.
    let _ = crate::background_apply::schedule_home_apply();

    Ok(())
}

/// Reconcile the symlink directory after a successful home apply.
/// Rebuilds the directory from the manifest + store path index so it
/// exactly mirrors the TOML.
pub(super) fn reconcile_symlink_dir() {
    let Ok(packages_dir) = packages_dir() else {
        return;
    };
    let Ok(manifest) = HomePackages::load() else {
        return;
    };
    let Ok(index) = crate::store_path_index::StorePathIndex::load() else {
        return;
    };

    let names: Vec<String> = manifest.packages.iter().map(|p| p.name.clone()).collect();
    if let Err(e) = crate::symlink_dir::rebuild_symlink_dir(&packages_dir, &index, &names) {
        tracing::warn!("Failed to reconcile symlink directory: {e}");
    }
}
