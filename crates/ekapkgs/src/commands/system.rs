use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ekapkgs_nix::NixCommand;
use ekapkgs_nix::eval::BuildOutput;
use ekapkgs_nix::installable::Installable;
use jiff::Timestamp;
use yansi::Paint;

use self::activation::Action;
use crate::cli::{SystemCommand, SystemPackagesCommand};
use crate::config::{
    ClientConfig, SystemPackageEntry, SystemPackages, provenance_caller, provenance_timestamp,
};

mod activation;

const SYSTEM_PROFILE: &str = "/nix/var/nix/profiles/system";

/// Resolve the profile path. Named profiles live under `system-profiles/`.
fn resolve_profile_path(profile_name: Option<&str>) -> String {
    match profile_name {
        Some(name) => format!("/nix/var/nix/profiles/system-profiles/{name}"),
        None => SYSTEM_PROFILE.to_owned(),
    }
}

/// Options that modify activation behaviour.
struct ActivateOpts {
    profile_name: Option<String>,
    install_bootloader: bool,
    specialisation: Option<String>,
}

/// Fallback system installable when no hostname-based config is found.
const SYSTEM_INSTALLABLE_FALLBACK: &str = ".#config.system.build.toplevel";

/// Resolve the system installable. If the user provided one explicitly, use it.
/// Otherwise try `.#ekaosConfigurations.<hostname>` first (hostname-based
/// lookup for multi-host flakes), then fall back to the generic path.
fn resolve_system_installable(explicit: Option<&str>) -> String {
    if let Some(inst) = explicit {
        return inst.to_owned();
    }

    // Read the hostname for auto-detection.
    if let Some(hostname) = read_hostname() {
        let candidate = format!(".#ekaosConfigurations.{hostname}.config.system.build.toplevel");
        tracing::debug!("Probing {candidate}...");
        if ekapkgs_nix::eval::is_derivation(&candidate) {
            tracing::info!("Using system configuration for host '{hostname}'");
            return candidate;
        }
        tracing::debug!("{candidate} not found, trying fallback");
    }

    // Try the generic path.
    tracing::debug!("Using fallback {SYSTEM_INSTALLABLE_FALLBACK}");
    SYSTEM_INSTALLABLE_FALLBACK.to_owned()
}

/// Read the system hostname.
fn read_hostname() -> Option<String> {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

struct Generation {
    number: u64,
    path: PathBuf,
    created: Timestamp,
}

fn discover_generations(profile_path: &str) -> color_eyre::Result<Vec<Generation>> {
    let profile = Path::new(profile_path);
    let profile_dir = profile.parent().unwrap_or(Path::new("/"));
    let profile_base = profile.file_name().unwrap_or_default().to_string_lossy();
    let gen_prefix = format!("{profile_base}-");

    let mut generations: Vec<Generation> = std::fs::read_dir(profile_dir)?
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let number: u64 = name
                .strip_prefix(&gen_prefix)?
                .strip_suffix("-link")?
                .parse()
                .ok()?;
            let path = std::fs::read_link(e.path()).ok()?;
            let modified = e.metadata().ok()?.modified().ok()?;
            let created = Timestamp::try_from(modified).ok()?;
            Some(Generation {
                number,
                path,
                created,
            })
        })
        .collect();
    generations.sort_by_key(|g| g.number);
    Ok(generations)
}

/// The number of the generation `profile` points at.
///
/// nix-env points a profile at its generation link (`system-2-link`), so
/// the generation is read from the link name; several generations can
/// hold the same store path. A profile set some other way is matched by
/// its store path.
fn current_generation(profile: &str, generations: &[Generation]) -> Option<u64> {
    let target = std::fs::read_link(profile).ok()?;
    let base = Path::new(profile).file_name()?.to_string_lossy();
    let by_link = target
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(&format!("{base}-")))
        .and_then(|rest| rest.strip_suffix("-link"))
        .and_then(|n| n.parse().ok())
        .filter(|n| generations.iter().any(|g| g.number == *n));
    by_link.or_else(|| {
        let path = std::fs::canonicalize(profile).ok()?;
        generations
            .iter()
            .rev()
            .find(|g| std::fs::canonicalize(&g.path).ok().as_ref() == Some(&path))
            .map(|g| g.number)
    })
}

/// Nix profile for imperatively-installed system packages.
const PACKAGES_PROFILE: &str = "/nix/var/nix/profiles/ekapkgs-system-packages";

pub fn execute(command: SystemCommand) -> color_eyre::Result<()> {
    match command {
        SystemCommand::Switch {
            installable,
            dry_run,
            channel,
            install_bootloader,
            specialisation,
            profile_name,
            extra,
        } => {
            activation::prepare("switch")?;
            let inst = resolve_system_installable(installable.as_deref());
            if let Some(ch) = &channel {
                apply_channel(ch, &inst)?;
            }
            let opts = ActivateOpts {
                profile_name,
                install_bootloader,
                specialisation,
            };
            let action = if dry_run {
                Action::DryActivate
            } else {
                Action::Switch
            };
            cmd_activate(&inst, action, &extra, &opts)
        },
        SystemCommand::Boot {
            installable,
            channel,
            install_bootloader,
            specialisation,
            profile_name,
            extra,
        } => {
            activation::prepare("boot")?;
            let inst = resolve_system_installable(installable.as_deref());
            if let Some(ch) = &channel {
                apply_channel(ch, &inst)?;
            }
            let opts = ActivateOpts {
                profile_name,
                install_bootloader,
                specialisation,
            };
            cmd_activate(&inst, Action::Boot, &extra, &opts)
        },
        SystemCommand::Test {
            installable,
            specialisation,
            profile_name,
            extra,
        } => {
            activation::prepare("test")?;
            let inst = resolve_system_installable(installable.as_deref());
            let opts = ActivateOpts {
                profile_name,
                install_bootloader: false,
                specialisation,
            };
            cmd_activate(&inst, Action::Test, &extra, &opts)
        },
        SystemCommand::Build {
            installable,
            profile_name,
            extra,
        } => {
            let inst = resolve_system_installable(installable.as_deref());
            cmd_build(&inst, &extra, profile_name.as_deref())
        },
        SystemCommand::Diff { installable, extra } => {
            let inst = resolve_system_installable(installable.as_deref());
            cmd_diff(&inst, &extra)
        },
        SystemCommand::ListGenerations { json, profile_name } => {
            let profile = resolve_profile_path(profile_name.as_deref());
            cmd_list_generations(json, &profile)
        },
        SystemCommand::Rollback {
            generation,
            dry_run,
            profile_name,
        } => {
            if !dry_run {
                activation::prepare("rollback")?;
            }
            let profile = resolve_profile_path(profile_name.as_deref());
            cmd_rollback(generation, dry_run, &profile)
        },
        SystemCommand::UpdateCheck {
            installable,
            json,
            extra,
        } => {
            let inst = resolve_system_installable(installable.as_deref());
            cmd_update_check(&inst, json, &extra)
        },
        SystemCommand::PruneBootEntries {
            boot_mount,
            gc,
            dry_run,
        } => cmd_prune_boot_entries(&boot_mount, gc, dry_run),
        SystemCommand::Update { installable, extra } => {
            activation::prepare("update")?;
            let inst = resolve_system_installable(installable.as_deref());
            cmd_update(&inst, &extra)
        },
        SystemCommand::Packages { command } => cmd_packages(command),
    }
}

/// Update the flake lock to point a configured input at a specific channel
/// (branch). Reads `channel_input` and `channel_url` from the client config.
fn apply_channel(channel: &str, installable: &str) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;
    let input = config.defaults.channel_input.as_deref().ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "`--channel` requires `channel_input` in config (~/.config/ekapkgs/config.toml)"
        )
    })?;
    let base_url = config.defaults.channel_url.as_deref().ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "`--channel` requires `channel_url` in config (~/.config/ekapkgs/config.toml)"
        )
    })?;

    let flake_ref = format!("{base_url}/{channel}");
    tracing::info!("Switching channel: {input} → {flake_ref}");

    // Resolve the flake directory from the installable (everything before #).
    let flake_dir = installable
        .split_once('#')
        .map_or(installable, |(flake, _)| flake);

    let status = Command::new("nix")
        .arg("flake")
        .arg("lock")
        .arg(flake_dir)
        .arg("--override-input")
        .arg(input)
        .arg(&flake_ref)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| color_eyre::eyre::eyre!("failed to run nix flake lock: {e}"))?;

    if !status.success() {
        return Err(color_eyre::eyre::eyre!(
            "Failed to update flake input for channel '{channel}' (exit {})",
            status.code().unwrap_or(1)
        ));
    }

    Ok(())
}

fn cmd_activate(
    installable: &str,
    action: Action,
    extra: &[String],
    opts: &ActivateOpts,
) -> color_eyre::Result<()> {
    let system_path = build_system(installable, extra)?;
    let profile = resolve_profile_path(opts.profile_name.as_deref());

    activation::apply(&activation::Request {
        profile: &profile,
        generation: Path::new(&system_path),
        existing_generation: None,
        specialisation: opts.specialisation.as_deref(),
        action,
        install_bootloader: opts.install_bootloader,
    })?;
    if action == Action::DryActivate {
        return Ok(());
    }

    tracing::info!("System activation complete");

    // Populate the store path index from the built closure.
    populate_store_path_index(&system_path);

    Ok(())
}

fn cmd_update(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    // Update flake inputs.
    tracing::info!("Updating flake inputs...");
    NixCommand::new(&["flake", "update"]).stream()?;

    // Invalidate the store path index.
    if let Ok(mut index) = crate::store_path_index::StorePathIndex::load() {
        index.invalidate();
        let _ = index.save();
        tracing::info!("Store path index invalidated");
    }

    // Rebuild and activate.
    let opts = ActivateOpts {
        profile_name: None,
        install_bootloader: false,
        specialisation: None,
    };
    cmd_activate(installable, Action::Switch, extra, &opts)
}

/// Populate the store path index from the closure of a built store path.
fn populate_store_path_index(store_path: &str) {
    let inst = Installable::new(store_path);
    match ekapkgs_nix::store::closure_path_info(&inst) {
        Ok(entries) => {
            let paths: Vec<String> = entries.into_iter().map(|e| e.path).collect();
            match crate::store_path_index::StorePathIndex::load() {
                Ok(mut index) => {
                    index.populate_from_closure(&paths);
                    if let Err(e) = index.save() {
                        tracing::warn!("Failed to save store path index: {e}");
                    } else {
                        tracing::info!(
                            "Updated store path index ({} entries)",
                            index.entries.len()
                        );
                    }
                },
                Err(e) => tracing::warn!("Failed to load store path index: {e}"),
            }
        },
        Err(e) => {
            tracing::debug!("Could not populate store path index: {e}");
        },
    }
}

fn cmd_build(
    installable: &str,
    extra: &[String],
    profile_name: Option<&str>,
) -> color_eyre::Result<()> {
    let store_path = build_system(installable, extra)?;

    // Optionally set the profile without activating.
    if let Some(name) = profile_name {
        let profile = resolve_profile_path(Some(name));
        let profile_dir = Path::new(&profile).parent().unwrap_or(Path::new("/"));
        if !profile_dir.exists() {
            let _ = Command::new("sudo")
                .arg("mkdir")
                .arg("-p")
                .arg(profile_dir)
                .status();
        }
        tracing::info!("Setting profile {profile}...");
        let status = Command::new("sudo")
            .arg("nix-env")
            .arg("--profile")
            .arg(&profile)
            .arg("--set")
            .arg(&store_path)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| color_eyre::eyre::eyre!("failed to set system profile: {e}"))?;
        if !status.success() {
            return Err(color_eyre::eyre::eyre!(
                "Failed to set system profile (exit {})",
                status.code().unwrap_or(1)
            ));
        }
    }

    println!("{store_path}");
    Ok(())
}

fn cmd_diff(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let new_path = build_system(installable, extra)?;
    let current = "/run/current-system";

    if !Path::new(current).exists() {
        return Err(color_eyre::eyre::eyre!(
            "{current} does not exist — is this a NixOS system?"
        ));
    }

    let current_resolved = std::fs::read_link(current)
        .unwrap_or_else(|_| PathBuf::from(current))
        .to_string_lossy()
        .into_owned();

    if current_resolved == new_path {
        println!("System is up to date.");
        std::process::exit(1);
    }

    NixCommand::new(&["store", "diff-closures"])
        .arg(&current_resolved)
        .arg(&new_path)
        .stream()?;

    Ok(())
}

fn cmd_update_check(
    installable: &str,
    json_output: bool,
    extra: &[String],
) -> color_eyre::Result<()> {
    let new_path = build_system(installable, extra)?;
    let current = "/run/current-system";

    if !Path::new(current).exists() {
        return Err(color_eyre::eyre::eyre!(
            "{current} does not exist — is this a NixOS system?"
        ));
    }

    let current_resolved = std::fs::read_link(current)
        .unwrap_or_else(|_| PathBuf::from(current))
        .to_string_lossy()
        .into_owned();

    let up_to_date = current_resolved == new_path;

    if json_output {
        let result = serde_json::json!({
            "updates_available": !up_to_date,
            "current": current_resolved,
            "new": new_path,
        });
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if up_to_date {
        println!("System is up to date.");
    } else {
        println!("Updates available.");
        println!("  Current: {current_resolved}");
        println!("  New:     {new_path}");
        println!("{}", "Run `ekapkgs system switch` to apply.".dim());
    }

    if up_to_date {
        std::process::exit(1);
    }

    Ok(())
}

fn build_system(installable: &str, extra: &[String]) -> color_eyre::Result<String> {
    let config = ClientConfig::load()?;
    let inst = Installable::new(installable);

    // Pre-fetch from cache if configured.
    if let Some(cache) = config.primary_cache() {
        let spinner = ekapkgs_ui::progress::spinner("Evaluating system closure...");
        match crate::build_closure::build_closure_paths(
            &cache.url,
            &inst,
            crate::build_closure::Goal::Outputs,
        ) {
            Ok(closure_paths) => {
                spinner.finish_and_clear();
                crate::prefetch::prefetch_closure(&config, &closure_paths)?;
            },
            Err(_) => {
                spinner.finish_and_clear();
            },
        }
    }

    // Build.
    tracing::info!("Building system configuration...");
    // A configuration has the single output `out`.
    let path = ekapkgs_nix::eval::build_out_paths(&inst, extra)?.swap_remove(0);

    tracing::info!("Built {}", path);
    Ok(path)
}

fn cmd_list_generations(json_output: bool, profile: &str) -> color_eyre::Result<()> {
    let generations = discover_generations(profile)?;

    if generations.is_empty() {
        if json_output {
            println!("[]");
        } else {
            println!("No system generations found.");
        }
        return Ok(());
    }

    let current = current_generation(profile, &generations);

    if json_output {
        let entries: Vec<serde_json::Value> = generations
            .iter()
            .map(|g| {
                serde_json::json!({
                    "number": g.number,
                    "path": g.path.to_string_lossy(),
                    "created_at": g.created.to_string(),
                    "current": current == Some(g.number),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        for g in &generations {
            let marker = if current == Some(g.number) {
                " (current)"
            } else {
                ""
            };
            println!("{:>4}  {}{marker}", g.number, g.path.display());
        }
    }

    Ok(())
}

fn cmd_rollback(target_gen: Option<u64>, dry_run: bool, profile: &str) -> color_eyre::Result<()> {
    let generations = discover_generations(profile)?;
    let current = current_generation(profile, &generations);

    let target = match target_gen {
        Some(num) => generations
            .iter()
            .find(|g| g.number == num)
            .ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "Generation {num} not found. Use `ekapkgs system list-generations` to see \
                     available generations."
                )
            })?,
        None => {
            // Find the generation before the current one.
            let current_idx = current.and_then(|n| generations.iter().position(|g| g.number == n));
            match current_idx {
                Some(idx) if idx > 0 => &generations[idx - 1],
                Some(_) => {
                    return Err(color_eyre::eyre::eyre!(
                        "Already at the oldest generation, nothing to roll back to"
                    ));
                },
                None => generations
                    .last()
                    .ok_or_else(|| color_eyre::eyre::eyre!("No system generations found"))?,
            }
        },
    };

    if current == Some(target.number) {
        tracing::warn!(
            "Generation {} is already the active generation",
            target.number
        );
        return Ok(());
    }

    let (target_num, target_path) = (target.number, &target.path);
    tracing::info!(
        "Rolling back to generation {target_num}: {}",
        target_path.display()
    );

    if dry_run {
        println!("Dry run:");
        println!("  Would roll back to generation {target_num}");
        println!("  System path: {}", target_path.display());
        return Ok(());
    }

    // Switch the profile to the existing generation, as `nixos-rebuild
    // --rollback` does, rather than adding a new one that holds the same
    // system: repeated rollbacks keep walking back.
    activation::apply(&activation::Request {
        profile,
        generation: target_path,
        existing_generation: Some(target_num),
        specialisation: None,
        action: Action::Switch,
        install_bootloader: false,
    })?;

    tracing::info!("Rolled back to generation {target_num}");
    Ok(())
}

fn cmd_prune_boot_entries(boot_mount: &str, gc: bool, dry_run: bool) -> color_eyre::Result<()> {
    if gc {
        tracing::info!("Running garbage collection...");
        let mut cmd = Command::new("sudo");
        cmd.arg("nix-collect-garbage").arg("-d");
        if dry_run {
            cmd.arg("--dry-run");
        }
        let status = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| color_eyre::eyre::eyre!("failed to run nix-collect-garbage: {e}"))?;

        if !status.success() {
            return Err(color_eyre::eyre::eyre!(
                "Garbage collection failed (exit {})",
                status.code().unwrap_or(1)
            ));
        }
    }

    // Collect active generations from the system profile and every
    // named profile under system-profiles/.
    let active = collect_active_generations()?;
    if active.is_empty() {
        println!("No active system generations found.");
        return Ok(());
    }

    tracing::info!("Active generations: {:?}", active);

    let removed = prune_boot_dir(Path::new(boot_mount), &active, dry_run)?;

    if removed == 0 {
        println!("No orphaned boot entries found.");
    } else if dry_run {
        println!("Would remove {removed} file(s). Run without --dry-run to delete.");
    } else {
        println!("Removed {removed} orphaned file(s).");
    }

    Ok(())
}

/// Directories (relative to the boot mount) that the systemd-boot builder
/// copies kernels, initrds and devicetrees into. ekaos uses `EFI/ekaos`;
/// `EFI/nixos` is what NixOS's builder uses, left behind on systems that
/// were installed or previously booted by NixOS.
const BOOT_FILE_DIRS: &[&str] = &["EFI/ekaos", "EFI/nixos"];

/// Directory (relative to the boot mount) holding Type #2 UKI files.
const UKI_DIR: &str = "EFI/Linux";

/// A system generation: the named profile (`None` for the main
/// `system` profile) and the generation number.
type GenerationId = (Option<String>, u64);

/// Remove boot entries, kernel/initrd files and UKIs under `boot_path`
/// that belong to generations not in `active`. Returns the number of
/// files removed (or that would be removed in a dry run).
fn prune_boot_dir(
    boot_path: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let entries_dir = boot_path.join("loader/entries");
    let mut removed = 0u64;

    // Prune BLS entry files (nixos[-profile]-generation-N*.conf).
    if entries_dir.is_dir() {
        let (entry_removed, referenced_files) = prune_entry_files(&entries_dir, active, dry_run)?;
        removed += entry_removed;

        // Prune kernel/initrd files that no surviving entry references.
        // With no references at all, something is off (or every entry is
        // gone) — keep the files rather than risk an unbootable ESP.
        if referenced_files.is_empty() {
            tracing::warn!("No boot entry references any kernel or initrd; not pruning EFI files");
        } else {
            for dir in BOOT_FILE_DIRS {
                let path = boot_path.join(dir);
                if path.is_dir() {
                    removed += prune_efi_files(&path, dir, &referenced_files, dry_run)?;
                }
            }
        }
    }

    // Prune orphaned UKI files (ekaos[-profile]-generation-N*.efi).
    let uki_dir = boot_path.join(UKI_DIR);
    if uki_dir.is_dir() {
        removed += prune_uki_files(&uki_dir, active, dry_run)?;
    }

    Ok(removed)
}

/// Collect the generations that have profile links, for the main system
/// profile and each named profile in `system-profiles/`.
fn collect_active_generations() -> color_eyre::Result<HashSet<GenerationId>> {
    let mut active: HashSet<GenerationId> = discover_generations(SYSTEM_PROFILE)?
        .into_iter()
        .map(|g| (None, g.number))
        .collect();

    let profiles_dir = Path::new("/nix/var/nix/profiles/system-profiles");
    if let Ok(dir) = std::fs::read_dir(profiles_dir) {
        for entry in dir.filter_map(std::result::Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with("-link") {
                continue;
            }
            let profile = resolve_profile_path(Some(&name));
            for g in discover_generations(&profile)? {
                active.insert((Some(name.clone()), g.number));
            }
        }
    }

    Ok(active)
}

/// Parse the profile and generation from a file name written by the
/// systemd-boot builder.
///
/// `prefix` is `nixos` for BLS entries and `ekaos` for UKIs; `ext` is
/// `.conf` or `.efi`. Matches names like:
///   nixos-generation-42.conf
///   nixos-generation-42-specialisation-foo.conf
///   nixos-myprofile-generation-42.conf
///   nixos-generation-42+3-0.conf         (boot counting: tries left, done)
///   nixos-generation-42+2.conf           (boot counting: tries left)
///   ekaos-generation-42-specialisation-foo.efi
fn parse_boot_file_name(filename: &str, prefix: &str, ext: &str) -> Option<GenerationId> {
    let stem = filename.strip_suffix(ext)?;
    let rest = stem.strip_prefix(prefix)?;
    let stem = strip_boot_counter(rest);

    // Use the last "-generation-<digits>" that is followed by the end of
    // the name or a specialisation, like the builder's greedy regex.
    let marker = "-generation-";
    let mut found = None;
    for (idx, _) in stem.match_indices(marker) {
        let after = &stem[idx + marker.len()..];
        let digits = after
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after.len());
        if digits == 0 {
            continue;
        }
        let tail = &after[digits..];
        if !(tail.is_empty() || tail.starts_with("-specialisation-")) {
            continue;
        }
        let Ok(number) = after[..digits].parse() else {
            continue;
        };
        let profile = match &stem[..idx] {
            "" => None,
            p => Some(p.strip_prefix('-')?.to_owned()),
        };
        found = Some((profile, number));
    }
    found
}

/// Strip a systemd boot counting suffix (`+LEFT` or `+LEFT-DONE`).
fn strip_boot_counter(stem: &str) -> &str {
    let Some((base, counter)) = stem.rsplit_once('+') else {
        return stem;
    };
    let mut parts = counter.splitn(2, '-');
    let is_num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let left_ok = parts.next().is_some_and(is_num);
    let done_ok = parts.next().is_none_or(is_num);
    if left_ok && done_ok { base } else { stem }
}

/// Remove orphaned .conf entry files. Returns (count_removed, set of
/// boot files still referenced by surviving entries, as lowercase paths
/// relative to the boot mount).
fn prune_entry_files(
    entries_dir: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<(u64, HashSet<String>)> {
    let mut removed = 0u64;
    let mut referenced_files = HashSet::new();

    for entry in std::fs::read_dir(entries_dir)?.filter_map(std::result::Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".conf") {
            continue;
        }

        let orphaned = parse_boot_file_name(&name, "nixos", ".conf")
            .is_some_and(|generation| !active.contains(&generation));

        if orphaned {
            if dry_run {
                println!("  Would remove entry: {name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed entry: {name}");
            }
            removed += 1;
        } else if let Ok(contents) = std::fs::read_to_string(entry.path()) {
            // Every surviving entry (ours or not) keeps its files alive.
            collect_efi_refs(&contents, &mut referenced_files);
        }
    }

    Ok((removed, referenced_files))
}

/// Extract the files referenced by a boot entry's linux/initrd/devicetree
/// lines, as lowercase paths relative to the boot mount (the ESP is FAT,
/// so names are case-insensitive).
fn collect_efi_refs(contents: &str, refs: &mut HashSet<String>) {
    for line in contents.lines() {
        let mut words = line.split_whitespace();
        let (Some(key), Some(path)) = (words.next(), words.next()) else {
            continue;
        };
        if matches!(key, "linux" | "initrd" | "devicetree" | "efi") {
            // Path is like /EFI/ekaos/hash-name.efi.
            refs.insert(path.trim_start_matches('/').to_lowercase());
        }
    }
}

/// Remove files in `dir` (`rel_dir` relative to the boot mount) that
/// aren't referenced by any surviving boot entry.
fn prune_efi_files(
    dir: &Path,
    rel_dir: &str,
    referenced: &HashSet<String>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let mut removed = 0u64;

    for entry in std::fs::read_dir(dir)?.filter_map(std::result::Result::ok) {
        if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(true) {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel_dir}/{name}").to_lowercase();
        if !referenced.contains(&rel) {
            if dry_run {
                println!("  Would remove EFI file: {rel_dir}/{name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed EFI file: {rel_dir}/{name}");
            }
            removed += 1;
        }
    }

    Ok(removed)
}

/// Remove UKI files for generations that no longer exist.
fn prune_uki_files(
    uki_dir: &Path,
    active: &HashSet<GenerationId>,
    dry_run: bool,
) -> color_eyre::Result<u64> {
    let mut removed = 0u64;

    for entry in std::fs::read_dir(uki_dir)?.filter_map(std::result::Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(generation) = parse_boot_file_name(&name, "ekaos", ".efi") else {
            continue;
        };

        if !active.contains(&generation) {
            if dry_run {
                println!("  Would remove UKI: {name}");
            } else {
                std::fs::remove_file(entry.path())?;
                println!("  Removed UKI: {name}");
            }
            removed += 1;
        }
    }

    Ok(removed)
}

// ---------------------------------------------------------------------------
// Packages
// ---------------------------------------------------------------------------

fn cmd_packages(command: SystemPackagesCommand) -> color_eyre::Result<()> {
    match command {
        SystemPackagesCommand::Add { packages, flake } => {
            cmd_packages_add(&packages, flake.as_deref())
        },
        SystemPackagesCommand::Remove { packages } => cmd_packages_remove(&packages),
        SystemPackagesCommand::Present { packages } => cmd_packages_present(&packages),
        SystemPackagesCommand::Missing { packages } => cmd_packages_missing(&packages),
        SystemPackagesCommand::List { json, provenance } => cmd_packages_list(json, provenance),
        SystemPackagesCommand::Export { output } => cmd_packages_export(output.as_deref()),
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
        if manifest.packages.iter().any(|p| p.name == *name) {
            tracing::warn!("{name} is already in the manifest, skipping");
            continue;
        }

        // Validate the package name against the search index.
        crate::package_validate::validate_package_name(name, &effective_flake)?;

        let entry = SystemPackageEntry {
            name: name.clone(),
            flake: flake_override.map(str::to_owned),
            added_at: Some(provenance_timestamp()),
            added_by: Some(provenance_caller()),
        };
        let installable = manifest.resolve_installable(&entry);

        // System packages still use nix profile install (requires sudo),
        // but we validate first and cache the result.
        tracing::info!("Installing {installable}...");
        let status = Command::new("sudo")
            .arg("nix")
            .arg("profile")
            .arg("install")
            .arg("--profile")
            .arg(PACKAGES_PROFILE)
            .arg(&installable)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| color_eyre::eyre::eyre!("failed to run nix profile install: {e}"))?;

        if !status.success() {
            return Err(color_eyre::eyre::eyre!(
                "Failed to install {installable} (exit {})",
                status.code().unwrap_or(1)
            ));
        }

        // Cache in the store path index for next time.
        let outputs: Result<Vec<BuildOutput>, _> = NixCommand::new(&["build"])
            .arg(&installable)
            .arg("--no-link")
            .arg("--json")
            .json();
        if let Ok(outputs) = outputs {
            if let Some(store_path) = outputs.first().and_then(BuildOutput::out) {
                index.add_from_build_output(name, store_path);
                let _ = index.save();
            }
        }

        manifest.add(entry);
        manifest.save()?;
        added += 1;
    }

    if added > 0 {
        println!(
            "Added {added} package(s) to {}",
            SystemPackages::manifest_path().display()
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
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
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

/// Check if all packages are present.
fn cmd_packages_present(packages: &[String]) -> color_eyre::Result<()> {
    let manifest = SystemPackages::load()?;

    for name in packages {
        if manifest.packages.iter().any(|p| p.name == *name) {
            continue;
        }
        if which::which(name).is_ok() {
            continue;
        }
        std::process::exit(1);
    }
    Ok(())
}

/// Check if all packages are missing.
fn cmd_packages_missing(packages: &[String]) -> color_eyre::Result<()> {
    let manifest = SystemPackages::load()?;

    for name in packages {
        if manifest.packages.iter().any(|p| p.name == *name) {
            std::process::exit(1);
        }
        if which::which(name).is_ok() {
            std::process::exit(1);
        }
    }
    Ok(())
}

fn cmd_packages_list(json_output: bool, verbose: bool) -> color_eyre::Result<()> {
    let manifest = SystemPackages::load()?;

    if json_output {
        println!("{}", serde_json::to_string_pretty(&manifest.packages)?);
        return Ok(());
    }

    if manifest.packages.is_empty() {
        println!("No system packages installed.");
        println!(
            "{}",
            "Use `ekapkgs system packages add <package>` to add one.".dim()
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

fn cmd_packages_export(output: Option<&str>) -> color_eyre::Result<()> {
    let manifest = SystemPackages::load()?;
    let contents = toml::to_string_pretty(&manifest)?;

    if let Some(path) = output {
        std::fs::write(path, &contents)?;
        println!("Exported {} package(s) to {path}", manifest.packages.len());
    } else {
        print!("{contents}");
    }

    Ok(())
}

fn cmd_packages_import(file: &str, merge: bool) -> color_eyre::Result<()> {
    let contents = std::fs::read_to_string(file)?;
    let imported: SystemPackages = toml::from_str(&contents)?;
    let (old_manifest, _lock) = SystemPackages::load_locked()?;

    let mut manifest = if merge {
        let mut current = old_manifest.clone();
        for entry in imported.packages {
            current.remove(&entry.name);
            current.packages.push(entry);
        }
        current
    } else {
        imported.clone()
    };

    manifest.version = 1;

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

    // Sync the nix profile: install all packages from the manifest.
    let mut installed = 0u32;
    for entry in &manifest.packages {
        let installable = manifest.resolve_installable(entry);
        tracing::info!("Installing {installable}...");
        let status = Command::new("sudo")
            .arg("nix")
            .arg("profile")
            .arg("install")
            .arg("--profile")
            .arg(PACKAGES_PROFILE)
            .arg(&installable)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();

        match status {
            Ok(s) if s.success() => installed += 1,
            Ok(_) => tracing::warn!("Failed to install {}", entry.name),
            Err(e) => tracing::warn!("Failed to install {}: {e}", entry.name),
        }
    }

    println!(
        "Imported {} package(s) ({installed} installed to profile)",
        manifest.packages.len()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generation(number: u64, path: &Path) -> Generation {
        Generation {
            number,
            path: path.to_owned(),
            created: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn the_current_generation_is_read_from_the_profile_link() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        // Generations 1 and 3 hold the same system
        for (n, target) in [(1, &a), (2, &b), (3, &a)] {
            std::os::unix::fs::symlink(target, dir.path().join(format!("system-{n}-link")))
                .unwrap();
        }
        let profile = dir.path().join("system");
        std::os::unix::fs::symlink("system-1-link", &profile).unwrap();
        let profile = profile.to_str().unwrap();

        let gens = discover_generations(profile).unwrap();
        assert_eq!(current_generation(profile, &gens), Some(1));

        std::fs::remove_file(profile).unwrap();
        std::os::unix::fs::symlink("system-3-link", profile).unwrap();
        assert_eq!(current_generation(profile, &gens), Some(3));

        // Not a generation link: matched by store path, newest first
        std::fs::remove_file(profile).unwrap();
        std::os::unix::fs::symlink(&a, profile).unwrap();
        assert_eq!(
            current_generation(profile, &[generation(1, &a), generation(3, &a)]),
            Some(3)
        );
    }

    fn active(gens: &[(Option<&str>, u64)]) -> HashSet<GenerationId> {
        gens.iter()
            .map(|(p, n)| (p.map(str::to_owned), *n))
            .collect()
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn entry(kernel: &str, initrd: &str) -> String {
        format!(
            "title ekaos\nsort-key nixos\nversion Generation 1\nlinux /{kernel}\ninitrd \
             /{initrd}\noptions init=/nix/store/x/init\n"
        )
    }

    #[test]
    fn boot_file_names_are_parsed_like_the_builder_writes_them() {
        let parse = |n| parse_boot_file_name(n, "nixos", ".conf");
        assert_eq!(parse("nixos-generation-42.conf"), Some((None, 42)));
        assert_eq!(
            parse("nixos-generation-42-specialisation-foo.conf"),
            Some((None, 42))
        );
        assert_eq!(
            parse("nixos-myprofile-generation-7.conf"),
            Some((Some("myprofile".to_owned()), 7))
        );
        assert_eq!(
            parse("nixos-my-profile-generation-7-specialisation-a-b.conf"),
            Some((Some("my-profile".to_owned()), 7))
        );
        // Boot counting suffixes
        assert_eq!(parse("nixos-generation-42+3-0.conf"), Some((None, 42)));
        assert_eq!(parse("nixos-generation-42+2.conf"), Some((None, 42)));
        assert_eq!(
            parse("nixos-generation-42-specialisation-foo+0-3.conf"),
            Some((None, 42))
        );
        // Not ours
        assert_eq!(parse("arch.conf"), None);
        assert_eq!(parse("nixos-generation-.conf"), None);
        assert_eq!(parse("nixos-generation-42.efi"), None);

        let uki = |n| parse_boot_file_name(n, "ekaos", ".efi");
        assert_eq!(uki("ekaos-generation-5.efi"), Some((None, 5)));
        assert_eq!(
            uki("ekaos-generation-5-specialisation-x.efi"),
            Some((None, 5))
        );
        assert_eq!(
            uki("ekaos-work-generation-5.efi"),
            Some((Some("work".to_owned()), 5))
        );
        assert_eq!(uki("other-generation-5.efi"), None);
    }

    #[test]
    fn prune_removes_orphans_from_an_ekaos_esp() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        // Generation 1 is gone; 2 is live with boot counting; 3 is live.
        write(
            esp,
            "loader/entries/nixos-generation-1.conf",
            &entry(
                "EFI/ekaos/aaa-linux-6.1-bzImage.efi",
                "EFI/ekaos/bbb-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-1-specialisation-x.conf",
            &entry(
                "EFI/ekaos/aaa-linux-6.1-bzImage.efi",
                "EFI/ekaos/ccc-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-2+3-0.conf",
            &entry(
                "EFI/ekaos/ddd-linux-6.6-bzImage.efi",
                "EFI/ekaos/eee-initrd-initrd.efi",
            ),
        );
        write(
            esp,
            "loader/entries/nixos-generation-3.conf",
            &entry(
                "EFI/ekaos/ddd-linux-6.6-bzImage.efi",
                "EFI/ekaos/fff-initrd-initrd.efi",
            ),
        );
        // A profile entry whose number collides with a dead system generation
        write(
            esp,
            "loader/entries/nixos-work-generation-1.conf",
            &entry(
                "EFI/ekaos/ggg-linux-6.6-bzImage.efi",
                "EFI/ekaos/hhh-initrd-initrd.efi",
            ),
        );
        // A foreign entry is left alone, and so are the files it uses
        write(
            esp,
            "loader/entries/windows.conf",
            "title Windows\nefi /EFI/Microsoft/Boot/bootmgfw.efi\n",
        );
        for f in [
            "aaa-linux-6.1-bzImage.efi",
            "bbb-initrd-initrd.efi",
            "ccc-initrd-initrd.efi",
            "ddd-linux-6.6-bzImage.efi",
            "eee-initrd-initrd.efi",
            "fff-initrd-initrd.efi",
            "ggg-linux-6.6-bzImage.efi",
            "hhh-initrd-initrd.efi",
        ] {
            write(esp, &format!("EFI/ekaos/{f}"), "");
        }
        // Leftovers from a NixOS install that no entry references
        write(esp, "EFI/nixos/old-linux-bzImage.efi", "");
        // UKIs
        for f in [
            "ekaos-generation-1.efi",
            "ekaos-generation-1-specialisation-x.efi",
            "ekaos-generation-3.efi",
            "ekaos-work-generation-1.efi",
            "ekaos-work-generation-9.efi",
            "other-distro.efi",
        ] {
            write(esp, &format!("EFI/Linux/{f}"), "");
        }

        let live = active(&[(None, 2), (None, 3), (Some("work"), 1)]);

        // A dry run counts but removes nothing
        let before = std::fs::read_dir(esp.join("EFI/ekaos")).unwrap().count();
        let would = prune_boot_dir(esp, &live, true).unwrap();
        assert_eq!(
            std::fs::read_dir(esp.join("EFI/ekaos")).unwrap().count(),
            before
        );

        let removed = prune_boot_dir(esp, &live, false).unwrap();
        assert_eq!(removed, would);

        let names = |rel: &str| -> HashSet<String> {
            std::fs::read_dir(esp.join(rel))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        let set = |v: &[&str]| -> HashSet<String> { v.iter().map(|s| (*s).to_owned()).collect() };

        assert_eq!(
            names("loader/entries"),
            set(&[
                "nixos-generation-2+3-0.conf",
                "nixos-generation-3.conf",
                "nixos-work-generation-1.conf",
                "windows.conf",
            ])
        );
        assert_eq!(
            names("EFI/ekaos"),
            set(&[
                "ddd-linux-6.6-bzImage.efi",
                "eee-initrd-initrd.efi",
                "fff-initrd-initrd.efi",
                "ggg-linux-6.6-bzImage.efi",
                "hhh-initrd-initrd.efi",
            ])
        );
        assert!(names("EFI/nixos").is_empty());
        assert_eq!(
            names("EFI/Linux"),
            set(&[
                "ekaos-generation-3.efi",
                "ekaos-work-generation-1.efi",
                "other-distro.efi",
            ])
        );
        // 2 entries + 3 ekaos files + 1 nixos file + 3 UKIs
        assert_eq!(removed, 9);
    }

    #[test]
    fn prune_keeps_files_still_used_by_a_nixos_built_entry() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        write(
            esp,
            "loader/entries/nixos-generation-4.conf",
            &entry(
                "EFI/nixos/kkk-linux-bzImage.efi",
                "EFI/nixos/lll-initrd-initrd.efi",
            ),
        );
        write(esp, "EFI/nixos/kkk-linux-bzImage.efi", "");
        write(esp, "EFI/nixos/lll-initrd-initrd.efi", "");
        write(esp, "EFI/nixos/mmm-initrd-initrd.efi", "");

        let removed = prune_boot_dir(esp, &active(&[(None, 4)]), false).unwrap();
        assert_eq!(removed, 1);
        assert!(esp.join("EFI/nixos/kkk-linux-bzImage.efi").exists());
        assert!(esp.join("EFI/nixos/lll-initrd-initrd.efi").exists());
        assert!(!esp.join("EFI/nixos/mmm-initrd-initrd.efi").exists());
    }

    #[test]
    fn prune_keeps_kernels_when_no_entry_references_any() {
        let dir = tempfile::tempdir().unwrap();
        let esp = dir.path();
        write(
            esp,
            "loader/entries/nixos-generation-1.conf",
            &entry("EFI/ekaos/aaa.efi", "EFI/ekaos/bbb.efi"),
        );
        write(esp, "EFI/ekaos/aaa.efi", "");
        write(esp, "EFI/ekaos/bbb.efi", "");

        // Only the entry goes; with nothing left referencing the kernel
        // files, they are kept.
        let removed = prune_boot_dir(esp, &active(&[(None, 2)]), false).unwrap();
        assert_eq!(removed, 1);
        assert!(esp.join("EFI/ekaos/aaa.efi").exists());
        assert!(esp.join("EFI/ekaos/bbb.efi").exists());
    }
}
