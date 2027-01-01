//! Package manifest commands shared by `ekapkgs home packages` and
//! `ekapkgs system packages`.

use yansi::Paint;

use crate::config::TomlFile;
use crate::manifest::{PackageManifest, PackageScope};

/// Wording that differs between the home and system package commands.
pub struct Labels {
    /// Printed by `list` when the manifest is empty.
    pub empty: &'static str,
    /// The command that owns the manifest, e.g. `ekapkgs home`.
    pub command: &'static str,
}

pub const HOME: Labels = Labels {
    empty: "No packages installed.",
    command: "ekapkgs home",
};

pub const SYSTEM: Labels = Labels {
    empty: "No system packages installed.",
    command: "ekapkgs system",
};

/// Whether `name` is installed: in the manifest, or a binary on `PATH`
/// (which catches declaratively installed packages).
fn is_installed<S>(manifest: &PackageManifest<S>, name: &str) -> bool {
    manifest.contains(name) || which::which(name).is_ok()
}

/// Exit with code 1 unless every package is present.
pub fn present<S: PackageScope>(packages: &[String]) -> color_eyre::Result<()> {
    let manifest = PackageManifest::<S>::load()?;
    if !packages.iter().all(|name| is_installed(&manifest, name)) {
        std::process::exit(1);
    }
    Ok(())
}

/// Exit with code 1 if any package is present.
pub fn missing<S: PackageScope>(packages: &[String]) -> color_eyre::Result<()> {
    let manifest = PackageManifest::<S>::load()?;
    if packages.iter().any(|name| is_installed(&manifest, name)) {
        std::process::exit(1);
    }
    Ok(())
}

pub fn list<S: PackageScope>(
    json_output: bool,
    verbose: bool,
    labels: &Labels,
) -> color_eyre::Result<()> {
    let manifest = PackageManifest::<S>::load()?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&manifest.packages)?);
        return Ok(());
    }

    if manifest.packages.is_empty() {
        println!("{}", labels.empty);
        println!(
            "{}",
            format!(
                "Use `{} packages add <package>` to add one.",
                labels.command
            )
            .dim()
        );
        return Ok(());
    }

    if verbose {
        println!(
            "{:<24} {:<16} {:<20} {}",
            "NAME".bold(),
            "ADDED".bold(),
            "BY".bold(),
            "FLAKE".bold()
        );
        for entry in &manifest.packages {
            let flake_display = entry.flake.as_deref().unwrap_or(&manifest.flake);
            let added = entry.added_at.as_deref().unwrap_or("-");
            // Show just the date portion for compactness.
            let added_short = if added.len() >= 10 {
                &added[..10]
            } else {
                added
            };
            let by = entry.added_by.as_deref().unwrap_or("-");
            println!(
                "{:<24} {added_short:<16} {by:<20} {flake_display}",
                entry.name
            );
        }
    } else {
        for entry in &manifest.packages {
            let flake_display = entry.flake.as_deref().unwrap_or(&manifest.flake);
            println!(
                "  {} {}",
                entry.name.bold(),
                format!("({flake_display})").dim()
            );
        }
    }
    println!("\n{} package(s)", manifest.packages.len());

    Ok(())
}

pub fn export<S: PackageScope>(output: Option<&str>) -> color_eyre::Result<()> {
    let manifest = PackageManifest::<S>::load()?;
    let contents = toml::to_string_pretty(&manifest)?;

    if let Some(path) = output {
        std::fs::write(path, &contents)?;
        println!("Exported {} package(s) to {path}", manifest.packages.len());
    } else {
        print!("{contents}");
    }

    Ok(())
}

/// Read the manifest to import from `file` and combine it with `current`:
/// with `merge`, imported entries are added and win on a name conflict;
/// otherwise the imported manifest replaces `current`.
pub fn read_import<S: PackageScope>(
    file: &str,
    current: &PackageManifest<S>,
    merge: bool,
) -> color_eyre::Result<PackageManifest<S>> {
    let contents = std::fs::read_to_string(file)?;
    let imported: PackageManifest<S> = toml::from_str(&contents)?;
    let mut manifest = if merge {
        let mut manifest = current.clone();
        manifest.merge(imported.packages);
        manifest
    } else {
        imported
    };
    manifest.version = 1;
    Ok(manifest)
}
