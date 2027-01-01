use std::path::{Path, PathBuf};
use std::process::Command;

use ekapkgs_nix::NixCommand;
use ekapkgs_nix::installable::Installable;
use yansi::Paint;

use self::activation::{Action, CURRENT_SYSTEM};
use self::boot::cmd_prune_boot_entries;
use self::generations::{cmd_list_generations, current_generation, discover_generations};
use self::packages::cmd_packages;
use crate::cli::SystemCommand;
use crate::config::ClientConfig;
use crate::store_path_index::populate_store_path_index;

mod activation;
mod boot;
mod generations;
mod packages;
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

    crate::process::run_checked(
        Command::new("nix")
            .arg("flake")
            .arg("lock")
            .arg(flake_dir)
            .arg("--override-input")
            .arg(input)
            .arg(&flake_ref),
        "failed to run nix flake lock",
        |code| format!("Failed to update flake input for channel '{channel}' (exit {code})"),
    )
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
    super::update_flake_inputs()?;

    // Rebuild and activate.
    let opts = ActivateOpts {
        profile_name: None,
        install_bootloader: false,
        specialisation: None,
    };
    cmd_activate(installable, Action::Switch, extra, &opts)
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
        crate::process::run_checked(
            Command::new("sudo")
                .arg("nix-env")
                .arg("--profile")
                .arg(&profile)
                .arg("--set")
                .arg(&store_path),
            "failed to set system profile",
            |code| format!("Failed to set system profile (exit {code})"),
        )?;
    }

    println!("{store_path}");
    Ok(())
}

fn cmd_diff(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let new_path = build_system(installable, extra)?;
    let current_resolved = resolve_current_system()?;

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

/// The system `/run/current-system` points at, for comparing with a newly
/// built one.
fn resolve_current_system() -> color_eyre::Result<String> {
    let current = CURRENT_SYSTEM;

    if !Path::new(current).exists() {
        return Err(color_eyre::eyre::eyre!(
            "{current} does not exist — is this a NixOS system?"
        ));
    }

    Ok(std::fs::read_link(current)
        .unwrap_or_else(|_| PathBuf::from(current))
        .to_string_lossy()
        .into_owned())
}

fn cmd_update_check(
    installable: &str,
    json_output: bool,
    extra: &[String],
) -> color_eyre::Result<()> {
    let new_path = build_system(installable, extra)?;
    let current_resolved = resolve_current_system()?;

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
    crate::prefetch::prefetch_installable(
        &config,
        &inst,
        crate::build_closure::Goal::Outputs,
        "Evaluating system closure...",
    )?;

    // Build.
    tracing::info!("Building system configuration...");
    // A configuration has the single output `out`.
    let path = ekapkgs_nix::eval::build_out_paths(&inst, extra)?.swap_remove(0);

    tracing::info!("Built {}", path);
    Ok(path)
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
