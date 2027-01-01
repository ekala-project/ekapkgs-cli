use std::process::{Command, ExitStatus};

use ekapkgs_nix::installable::Installable;
use yansi::Paint;

use self::packages::{cmd_packages, reconcile_symlink_dir};
use self::services::cmd_services;
pub(super) use self::services::extract_ports;
use crate::cli::HomeCommand;
use crate::config::ClientConfig;
use crate::store_path_index::populate_store_path_index;

mod packages;
mod services;
mod units;

/// Standalone home eval path (faster, no system modules).
const HOME_INSTALLABLE_STANDALONE: &str = ".#config.home.build.activationPackage";
/// Full system eval path (has bridge.nix alias).
const HOME_INSTALLABLE_SYSTEM: &str = ".#config.system.build.home";

/// Resolve the home installable. If the user provided one explicitly, use it.
/// Otherwise try the standalone path first (faster eval, fewer modules), and
/// fall back to the full system path.
fn resolve_home_installable(explicit: Option<&str>) -> String {
    if let Some(inst) = explicit {
        return inst.to_owned();
    }

    // Probe the standalone attribute with a quick `nix eval`.
    tracing::debug!("Probing {HOME_INSTALLABLE_STANDALONE}...");
    if ekapkgs_nix::eval::is_derivation(HOME_INSTALLABLE_STANDALONE) {
        tracing::info!("Using standalone home evaluator");
        HOME_INSTALLABLE_STANDALONE.to_owned()
    } else {
        tracing::debug!(
            "{HOME_INSTALLABLE_STANDALONE} not found, falling back to {HOME_INSTALLABLE_SYSTEM}"
        );
        HOME_INSTALLABLE_SYSTEM.to_owned()
    }
}

pub fn execute(command: HomeCommand) -> color_eyre::Result<()> {
    match command {
        HomeCommand::Switch { installable, extra } => {
            let inst = resolve_home_installable(installable.as_deref());
            cmd_switch(&inst, &extra)
        },
        HomeCommand::Build { installable, extra } => {
            let inst = resolve_home_installable(installable.as_deref());
            cmd_build(&inst, &extra)
        },
        HomeCommand::Update { installable, extra } => {
            let inst = resolve_home_installable(installable.as_deref());
            cmd_update(&inst, &extra)
        },
        HomeCommand::Generations => cmd_generations(),
        HomeCommand::Rollback => cmd_rollback(),
        HomeCommand::Packages { command } => cmd_packages(command),
        HomeCommand::Services { command } => cmd_services(command),
    }
}

// ---------------------------------------------------------------------------
// Switch / Build
// ---------------------------------------------------------------------------

fn cmd_switch(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let store_path = build_home(installable, extra)?;

    // Record the generation that is active now, so a failed activation can
    // restore it. A failed activation does not record a new generation, so
    // this is still the newest entry after the attempt.
    let prev_generation = find_current_generation();

    // Activate as current user (no sudo), and only the current user's home:
    // the combined package's top-level activate would apply every configured
    // user's files to this user's $HOME.
    let user = current_username()?;
    let activate_path = user_activation_script(std::path::Path::new(&store_path), &user)?;
    tracing::info!("Activating home configuration for {user}...");
    let status = run_activate(&activate_path)
        .map_err(|e| color_eyre::eyre::eyre!("failed to run activation script: {e}"))?;

    if !status.success() {
        // Activation failed — try to re-activate the previous generation
        // so the home directory isn't left in a broken state.
        if let Some((prev_num, prev_path)) = &prev_generation {
            let prev_str = prev_path.to_string_lossy();
            tracing::warn!(
                "Activation failed, rolling back to generation {prev_num} ({prev_str})..."
            );
            let prev_activate = format!("{prev_str}/activate");
            match run_activate(&prev_activate) {
                Ok(s) if s.success() => {
                    tracing::info!("Rolled back to generation {prev_num}");
                    // The failed activation may have linked new unit files.
                    units::reload();
                },
                Ok(s) => {
                    tracing::error!(
                        "Rollback activation also failed (exit {}); home may be in an \
                         inconsistent state — manually run: {prev_activate}",
                        crate::process::exit_code(s)
                    );
                },
                Err(e) => {
                    tracing::error!(
                        "Failed to run rollback activation: {e}; home may be in an inconsistent \
                         state — manually run: {prev_activate}"
                    );
                },
            }
        }
        return Err(color_eyre::eyre::eyre!(
            "Home activation failed (exit {})",
            crate::process::exit_code(status)
        ));
    }

    tracing::info!("Home configuration activated");

    // Start, restart and stop user units to match the new generation.
    if let Some((_, new_path)) = find_current_generation() {
        let old_path = prev_generation.as_ref().map(|(_, p)| p.as_path());
        units::reconcile(old_path, &new_path);
    }

    // Hint about session-vars.sh if it doesn't appear to be sourced.
    hint_session_vars();

    // Populate the store path index from the built closure.
    populate_store_path_index(&store_path);

    // Reconcile the symlink directory after apply.
    reconcile_symlink_dir();

    // Check if a re-apply was requested during this build.
    if crate::background_apply::check_and_clear_pending().unwrap_or(false) {
        tracing::info!("Re-apply requested during build, scheduling...");
        let _ = crate::background_apply::schedule_home_apply();
    }

    Ok(())
}

fn cmd_update(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    super::update_flake_inputs()?;

    // Rebuild and activate.
    cmd_switch(installable, extra)
}

fn cmd_rollback() -> color_eyre::Result<()> {
    let current = find_current_generation();
    let (prev_num, prev_path) = find_previous_generation().ok_or_else(|| {
        color_eyre::eyre::eyre!("No previous home generation found to roll back to")
    })?;

    let prev_str = prev_path.to_string_lossy();
    tracing::info!("Rolling back to generation {prev_num}: {prev_str}");

    let activate_path = format!("{prev_str}/activate");
    let status = run_activate(&activate_path)
        .map_err(|e| color_eyre::eyre::eyre!("failed to run activation script: {e}"))?;
    if !status.success() {
        return Err(color_eyre::eyre::eyre!(
            "Rollback activation failed (exit {})",
            crate::process::exit_code(status)
        ));
    }

    tracing::info!("Rolled back to generation {prev_num}");

    units::reconcile(current.as_ref().map(|(_, p)| p.as_path()), &prev_path);
    Ok(())
}

/// Run a home activation script with the terminal attached.
fn run_activate(path: &str) -> std::io::Result<ExitStatus> {
    Command::new(path).status()
}

/// Name of the user running the CLI, as the activation script's `whoami` sees it.
fn current_username() -> color_eyre::Result<String> {
    if let Ok(out) = std::process::Command::new("id").arg("-un").output() {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() && !name.is_empty() {
            return Ok(name);
        }
    }
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| color_eyre::eyre::eyre!("could not determine the current user"))
}

/// Pick the activation script for `user` from a built home package.
///
/// The combined package (`config.home.build.activationPackage`) holds one
/// activation package per configured user under `users/<name>/`. A per-user
/// package (`config.home.build.activationPackages.<name>`) is used as is.
fn user_activation_script(store_path: &std::path::Path, user: &str) -> color_eyre::Result<String> {
    let users_dir = store_path.join("users");
    if !users_dir.is_dir() {
        return Ok(store_path.join("activate").to_string_lossy().into_owned());
    }

    let user_dir = users_dir.join(user);
    if user_dir.join("activate").exists() {
        // Resolve `users/<name>` to the per-user package so the activation
        // records that store path as the generation, not a path inside the
        // combined package.
        let user_dir = std::fs::canonicalize(&user_dir).unwrap_or(user_dir);
        return Ok(user_dir.join("activate").to_string_lossy().into_owned());
    }

    let mut configured: Vec<String> = std::fs::read_dir(&users_dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    configured.sort();
    let configured = if configured.is_empty() {
        "none".to_owned()
    } else {
        configured.join(", ")
    };
    Err(color_eyre::eyre::eyre!(
        "this home configuration has no user '{user}' (configured users: {configured}); add \
         home.users.{user} or run as one of the configured users"
    ))
}

/// Find the active home generation (the newest recorded one).
fn find_current_generation() -> Option<(u64, std::path::PathBuf)> {
    read_generations(&dirs_path().ok()?.join("generations")).pop()
}

/// Find the generation before the active one, the target of `home rollback`.
fn find_previous_generation() -> Option<(u64, std::path::PathBuf)> {
    let mut entries = read_generations(&dirs_path().ok()?.join("generations"));
    entries.pop()?;
    entries.pop()
}

/// Read the numbered generation symlinks in `dir`, sorted oldest first.
fn read_generations(dir: &std::path::Path) -> Vec<(u64, std::path::PathBuf)> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut entries: Vec<(u64, std::path::PathBuf)> = read_dir
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let num: u64 = name.parse().ok()?;
            let target = std::fs::read_link(e.path()).ok()?;
            Some((num, target))
        })
        .collect();

    entries.sort_by_key(|(num, _)| *num);
    entries
}

fn cmd_build(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let store_path = build_home(installable, extra)?;
    println!("{store_path}");
    Ok(())
}

fn build_home(installable: &str, extra: &[String]) -> color_eyre::Result<String> {
    let config = ClientConfig::load()?;
    let inst = Installable::new(installable);

    // Pre-fetch from cache if configured.
    crate::prefetch::prefetch_installable(
        &config,
        &inst,
        crate::build_closure::Goal::Outputs,
        "Evaluating home closure...",
    )?;

    // Build.
    tracing::info!("Building home configuration...");
    // A configuration has the single output `out`.
    let path = ekapkgs_nix::eval::build_out_paths(&inst, extra)?.swap_remove(0);

    tracing::info!("Built {}", path);
    Ok(path)
}

// ---------------------------------------------------------------------------
// Generations
// ---------------------------------------------------------------------------

fn cmd_generations() -> color_eyre::Result<()> {
    let state_dir = dirs_path()?.join("generations");

    if !state_dir.exists() {
        println!("No generations found.");
        return Ok(());
    }

    let mut entries: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(&state_dir)?
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let num: u64 = name.parse().ok()?;
            let target = std::fs::read_link(e.path()).ok()?;
            Some((num, target))
        })
        .collect();

    entries.sort_by_key(|(num, _)| *num);

    if entries.is_empty() {
        println!("No generations found.");
        return Ok(());
    }

    let current_num = entries.last().map(|(num, _)| *num);
    for (num, target) in &entries {
        let marker = if Some(*num) == current_num {
            " (current)"
        } else {
            ""
        };
        println!("{num:>4}  {}{marker}", target.display());
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn home_dir() -> color_eyre::Result<std::path::PathBuf> {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .map_err(|_| color_eyre::eyre::eyre!("HOME environment variable not set"))
}

fn dirs_path() -> color_eyre::Result<std::path::PathBuf> {
    Ok(home_dir()?.join(".config/ekaos"))
}

/// Print a hint if `session-vars.sh` exists but the user's shell rc doesn't
/// appear to source it. Only checks on the first activation (when no
/// generations directory existed before) or when the file is clearly absent
/// from the rc.
fn hint_session_vars() {
    let Ok(home) = home_dir() else { return };
    let session_vars = home.join(".config/ekaos/session-vars.sh");
    if !session_vars.exists() {
        return;
    }

    // Check common shell rc files for a reference to session-vars.sh.
    let rc_files = [".bashrc", ".zshrc", ".config/fish/config.fish"];
    let needle = "session-vars.sh";

    for rc in &rc_files {
        if let Ok(contents) = std::fs::read_to_string(home.join(rc)) {
            if contents.contains(needle) {
                return;
            }
        }
    }

    println!(
        "\n{}",
        "Hint: source ~/.config/ekaos/session-vars.sh in your shell rc for PATH, environment \
         variables, and aliases:\n\n  # bash/zsh: add to ~/.bashrc or ~/.zshrc\n  . \
         \"$HOME/.config/ekaos/session-vars.sh\"\n\n  Or enable programs.bash in your home \
         configuration for automatic setup."
            .dim()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_generations(gens: &[u64]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for n in gens {
            std::os::unix::fs::symlink(
                format!("/nix/store/gen-{n}"),
                dir.path().join(n.to_string()),
            )
            .unwrap();
        }
        // Non-generation entries are ignored.
        std::fs::write(dir.path().join("README"), "").unwrap();
        dir
    }

    #[test]
    fn generations_sort_numerically() {
        let dir = make_generations(&[10, 2, 1]);
        let nums: Vec<u64> = read_generations(dir.path())
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(nums, vec![1, 2, 10]);
    }

    #[test]
    fn current_is_newest_and_previous_is_one_before() {
        let dir = make_generations(&[1, 2, 3]);
        let mut entries = read_generations(dir.path());
        let current = entries.pop().unwrap();
        assert_eq!(current, (3, "/nix/store/gen-3".into()));
        assert_eq!(entries.pop().unwrap().0, 2);
    }

    #[test]
    fn activation_script_selects_current_user() {
        let pkg = tempfile::tempdir().unwrap();
        for user in ["alice", "jon"] {
            let dir = pkg.path().join("users").join(user);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("activate"), "").unwrap();
        }

        let script = user_activation_script(pkg.path(), "jon").unwrap();
        assert!(script.ends_with("users/jon/activate"));

        let err = user_activation_script(pkg.path(), "bob")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no user 'bob'"), "{err}");
        assert!(err.contains("alice, jon"), "{err}");
    }

    #[test]
    fn activation_script_uses_per_user_package_directly() {
        let pkg = tempfile::tempdir().unwrap();
        std::fs::write(pkg.path().join("activate"), "").unwrap();
        let script = user_activation_script(pkg.path(), "anyone").unwrap();
        assert_eq!(script, pkg.path().join("activate").to_string_lossy());
    }

    #[test]
    fn missing_dir_has_no_generations() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_generations(&dir.path().join("generations")).is_empty());
    }
}
