//! Putting a built system generation into effect.
//!
//! ekaos toplevels, which declare an `ekaos-switch-version`, are switched
//! in-process by the `ekaos-switch` engine. Other toplevels, e.g. stock
//! NixOS, still bring their own `bin/switch-to-configuration`, which runs
//! as a child process.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use color_eyre::eyre::{WrapErr, eyre};
pub(super) use ekaos_switch::Action;

/// What to activate, and how.
pub(super) struct Request<'a> {
    /// The system profile the generation belongs to.
    pub profile: &'a str,
    /// The generation: the toplevel the profile points at.
    pub generation: &'a Path,
    /// The profile generation that already holds `generation`, e.g. when
    /// rolling back. The profile is switched to it instead of gaining a
    /// new generation.
    pub existing_generation: Option<u64>,
    pub specialisation: Option<&'a str>,
    pub action: Action,
    pub install_bootloader: bool,
}

/// How a toplevel is switched.
#[derive(Debug, PartialEq, Eq)]
enum Switcher {
    /// In-process, with the ekaos-switch engine.
    Engine,
    /// The toplevel's own `bin/switch-to-configuration`.
    Legacy,
}

/// Decide how to switch `toplevel`. A toplevel that declares a contract
/// this build does not implement is refused rather than guessed at.
fn switcher_for(toplevel: &Path) -> color_eyre::Result<Switcher> {
    match ekaos_switch::contract::check(toplevel) {
        Ok(_) => Ok(Switcher::Engine),
        Err(ekaos_switch::Error::NotSwitchable(_)) => Ok(Switcher::Legacy),
        Err(e) => Err(e.into()),
    }
}

/// The toplevel to activate: the generation, or one of its
/// specialisations.
fn target(generation: &Path, specialisation: Option<&str>) -> color_eyre::Result<PathBuf> {
    let Some(spec) = specialisation else {
        return Ok(generation.to_owned());
    };
    let path = generation.join("specialisation").join(spec);
    if !path.exists() {
        return Err(eyre!(
            "Specialisation '{spec}' not found at {}",
            path.display()
        ));
    }
    Ok(path)
}

/// Whether `action` makes the generation the profile's current one.
/// `test` and `dry-activate` leave the profile, and so the boot default,
/// alone.
fn sets_profile(action: Action) -> bool {
    matches!(action, Action::Switch | Action::Boot)
}

/// Get ready for a command that activates a generation. Call it first,
/// before building anything or starting any thread.
///
/// Fails when not running as root, so nothing is built in vain. Blocks
/// SIGHUP, so a switch keeps going when its terminal goes away, e.g. an
/// SSH session dropping mid-switch: stopping halfway would leave units
/// stopped. Threads started later and child processes inherit the mask.
pub(super) fn prepare(what: &str) -> color_eyre::Result<()> {
    if !nix::unistd::geteuid().is_root() {
        return Err(eyre!(
            "`ekapkgs system {what}` needs root; run it with sudo"
        ));
    }
    nix::sys::signal::SigSet::from(nix::sys::signal::Signal::SIGHUP)
        .thread_block()
        .wrap_err("blocking SIGHUP")
}

/// Activate a generation. On failure the profile and the running system
/// are put back to what they were before.
pub(super) fn apply(req: &Request<'_>) -> color_eyre::Result<()> {
    let toplevel = target(req.generation, req.specialisation)?;
    // Refuse an unknown contract before anything changes.
    let switcher = switcher_for(&toplevel)?;

    let before = Before {
        // Resolved through the generation link to the store path
        profile: std::fs::canonicalize(req.profile).ok(),
        generation: profile_generation(req.profile),
        system: std::fs::canonicalize(CURRENT_SYSTEM).ok(),
    };
    if sets_profile(req.action) {
        match req.existing_generation {
            Some(number) => switch_generation(req.profile, number)?,
            None => set_profile(req.profile, req.generation)?,
        }
    }

    let result = run(&switcher, &toplevel, req.action, req.install_bootloader);
    if let Err(e) = &result {
        tracing::error!("{e}");
        // Another switch holds the lock and nothing was activated, so
        // only the profile needs restoring.
        let reactivate = !matches!(
            e.downcast_ref::<ekaos_switch::Error>(),
            Some(ekaos_switch::Error::Locked)
        );
        roll_back(req, &before, reactivate);
    }
    result
}

const CURRENT_SYSTEM: &str = "/run/current-system";

/// The state an activation started from.
struct Before {
    /// What the profile pointed at.
    profile: Option<PathBuf>,
    /// The profile generation it was at.
    generation: Option<u64>,
    /// The running system, which differs from the profile after a `test`.
    system: Option<PathBuf>,
}

/// What a failed `action` has to put back into effect: the boot default
/// for `boot`, the running system otherwise.
fn rollback_target(action: Action, before: &Before) -> Option<&Path> {
    match action {
        Action::DryActivate => None,
        Action::Boot => before.profile.as_deref(),
        Action::Switch | Action::Test => before.system.as_deref(),
    }
}

/// The number of the generation `profile` is at, if it is at one.
fn profile_generation(profile: &str) -> Option<u64> {
    let generations = super::discover_generations(profile).ok()?;
    super::current_generation(profile, &generations)
}

/// How to put the profile back after a failed activation.
#[derive(Debug, PartialEq, Eq)]
enum ProfileRestore<'a> {
    /// Switch back to the generation it was at. The generation the failed
    /// activation added, if any, is kept, as nixos-rebuild does, but is no
    /// longer the default.
    Generation(u64),
    /// It pointed somewhere other than one of its generations: point it
    /// there again, which adds a generation.
    Path(&'a Path),
}

/// How to put the profile back to what `before` recorded, now that it is
/// at generation `now`; `None` when it needs nothing.
fn profile_restore(before: &Before, now: Option<u64>) -> Option<ProfileRestore<'_>> {
    match (before.generation, before.profile.as_deref()) {
        (Some(previous), _) if now == Some(previous) => None,
        (Some(previous), _) => Some(ProfileRestore::Generation(previous)),
        (None, Some(path)) => Some(ProfileRestore::Path(path)),
        // A new profile: there is nothing to go back to.
        (None, None) => None,
    }
}

/// Put back what was in effect before a failed activation.
fn roll_back(req: &Request<'_>, before: &Before, reactivate: bool) {
    if sets_profile(req.action) {
        restore_profile(req.profile, before);
    }
    if !reactivate {
        return;
    }
    let Some(previous) = rollback_target(req.action, before) else {
        return;
    };

    tracing::warn!(
        "Rolling back to the previous configuration ({})...",
        previous.display()
    );
    let rolled_back =
        switcher_for(previous).and_then(|switcher| run(&switcher, previous, req.action, false));
    match rolled_back {
        Ok(()) => tracing::info!("Rolled back to the previous configuration"),
        Err(e) => tracing::error!(
            "Rolling back also failed: {e:#}; the system may be in an inconsistent state"
        ),
    }
}

/// Point `profile` back at what it was at before the activation, without
/// adding a generation when it was at one. The profile is put back before
/// the previous configuration is reactivated, so the boot loader the
/// reactivation reinstalls defaults to it again.
fn restore_profile(profile: &str, before: &Before) {
    let restored = match profile_restore(before, profile_generation(profile)) {
        None => return,
        Some(ProfileRestore::Generation(number)) => switch_generation(profile, number)
            .map_err(|e| (e, format!("--switch-generation {number}"))),
        Some(ProfileRestore::Path(path)) => {
            set_profile(profile, path).map_err(|e| (e, format!("--set {}", path.display())))
        },
    };
    if let Err((e, args)) = restored {
        tracing::error!("{e:#}; restore the profile with: nix-env --profile {profile} {args}");
    }
}

fn run(
    switcher: &Switcher,
    toplevel: &Path,
    action: Action,
    install_bootloader: bool,
) -> color_eyre::Result<()> {
    tracing::info!("Activating ({})...", action.as_str());
    match switcher {
        Switcher::Engine => run_engine(toplevel, action, install_bootloader),
        Switcher::Legacy => run_legacy(toplevel, action, install_bootloader),
    }
}

fn run_engine(toplevel: &Path, action: Action, install_bootloader: bool) -> color_eyre::Result<()> {
    let outcome = ekaos_switch::switch(&ekaos_switch::Options {
        toplevel: toplevel.to_owned(),
        action,
        install_bootloader,
        ..Default::default()
    })?;

    if outcome.reboot_required {
        tracing::warn!(
            "This configuration changes the init system; reboot to finish switching to it"
        );
    }
    if !outcome.new_units.is_empty() {
        tracing::info!("New units: {}", outcome.new_units.join(", "));
    }
    let mut problems = Vec::new();
    if outcome.activation_failed {
        problems.push("the activation script failed".to_owned());
    }
    if !outcome.failed_jobs.is_empty() {
        let jobs: Vec<String> = outcome
            .failed_jobs
            .iter()
            .map(|j| format!("{} {}", j.kind, j.unit))
            .collect();
        problems.push(format!("jobs failed: {}", jobs.join(", ")));
    }
    // Units that were already failing before the switch are not the new
    // configuration's doing, and rolling back would not fix them.
    if !outcome.previously_failed_units.is_empty() {
        tracing::warn!(
            "Units that had already failed before the switch are still failing: {}",
            outcome.previously_failed_units.join(", ")
        );
    }
    let newly_failed: Vec<&str> = outcome.newly_failed_units().collect();
    if !newly_failed.is_empty() {
        problems.push(format!("units failed: {}", newly_failed.join(", ")));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(eyre!("Activation failed: {}", problems.join("; ")))
    }
}

fn run_legacy(toplevel: &Path, action: Action, install_bootloader: bool) -> color_eyre::Result<()> {
    let mut cmd = Command::new(toplevel.join("bin/switch-to-configuration"));
    cmd.arg(action.as_str());
    if install_bootloader {
        cmd.env("NIXOS_INSTALL_BOOTLOADER", "1");
    }
    let status = cmd
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .wrap_err("running switch-to-configuration")?;
    if status.success() {
        Ok(())
    } else {
        Err(eyre!(
            "Activation failed (exit {})",
            status.code().unwrap_or(1)
        ))
    }
}

/// Point `profile` at `generation`, adding a profile generation.
pub(super) fn set_profile(profile: &str, generation: &Path) -> color_eyre::Result<()> {
    if let Some(dir) = Path::new(profile).parent() {
        std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
    }
    tracing::info!("Setting system profile...");
    nix_env(profile, &["--set".as_ref(), generation.as_os_str()])
}

/// Point `profile` at its existing generation `number`, as
/// `nixos-rebuild --rollback` does; no generation is added.
fn switch_generation(profile: &str, number: u64) -> color_eyre::Result<()> {
    tracing::info!("Switching system profile to generation {number}...");
    nix_env(
        profile,
        &["--switch-generation".as_ref(), number.to_string().as_ref()],
    )
}

#[cfg(not(test))]
fn nix_env_program() -> std::ffi::OsString {
    "nix-env".into()
}

#[cfg(test)]
thread_local! {
    /// The nix-env the tests run instead of the real one.
    static NIX_ENV: std::cell::RefCell<std::ffi::OsString> =
        std::cell::RefCell::new("nix-env".into());
}

#[cfg(test)]
fn nix_env_program() -> std::ffi::OsString {
    NIX_ENV.with(|p| p.borrow().clone())
}

fn nix_env(profile: &str, args: &[&std::ffi::OsStr]) -> color_eyre::Result<()> {
    let status = Command::new(nix_env_program())
        .arg("--profile")
        .arg(profile)
        .args(args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .wrap_err("running nix-env")?;
    if status.success() {
        Ok(())
    } else {
        Err(eyre!(
            "Failed to update the system profile (exit {})",
            status.code().unwrap_or(1)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_switch_and_boot_set_the_profile() {
        assert!(sets_profile(Action::Switch));
        assert!(sets_profile(Action::Boot));
        assert!(!sets_profile(Action::Test));
        assert!(!sets_profile(Action::DryActivate));
    }

    #[test]
    fn rollback_restores_what_the_action_changed() {
        let before = Before {
            profile: Some(PathBuf::from("/nix/store/profile")),
            generation: Some(2),
            system: Some(PathBuf::from("/nix/store/running")),
        };
        let profile = Some(Path::new("/nix/store/profile"));
        let running = Some(Path::new("/nix/store/running"));
        assert_eq!(rollback_target(Action::Boot, &before), profile);
        assert_eq!(rollback_target(Action::Switch, &before), running);
        assert_eq!(rollback_target(Action::Test, &before), running);
        assert_eq!(rollback_target(Action::DryActivate, &before), None);
    }

    #[test]
    fn the_profile_goes_back_to_its_generation() {
        let before = Before {
            profile: Some(PathBuf::from("/nix/store/b")),
            generation: Some(2),
            system: None,
        };
        // A failed activation added generation 3, or switched to 1
        assert_eq!(
            profile_restore(&before, Some(3)),
            Some(ProfileRestore::Generation(2))
        );
        assert_eq!(
            profile_restore(&before, Some(1)),
            Some(ProfileRestore::Generation(2))
        );
        // nix-env reused the generation the profile was already at
        assert_eq!(profile_restore(&before, Some(2)), None);

        let unmanaged = Before {
            generation: None,
            ..before
        };
        assert_eq!(
            profile_restore(&unmanaged, Some(3)),
            Some(ProfileRestore::Path(Path::new("/nix/store/b")))
        );
        let new = Before {
            profile: None,
            ..unmanaged
        };
        assert_eq!(profile_restore(&new, Some(1)), None);
    }

    /// A profile with generations 1..=3, at generation 3, and a nix-env
    /// that handles `--set` and `--switch-generation` like the real one.
    struct FakeProfile {
        dir: tempfile::TempDir,
        profile: String,
    }

    impl FakeProfile {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for n in 1..=4 {
                std::fs::create_dir(dir.path().join(format!("store-{n}"))).unwrap();
            }
            for n in 1..=3 {
                std::os::unix::fs::symlink(
                    dir.path().join(format!("store-{n}")),
                    dir.path().join(format!("system-{n}-link")),
                )
                .unwrap();
            }
            let profile = dir.path().join("system");
            std::os::unix::fs::symlink("system-3-link", &profile).unwrap();

            let nix_env = dir.path().join("nix-env");
            std::fs::write(
                &nix_env,
                r#"#!/bin/sh
# nix-env --profile P (--set PATH | --switch-generation N)
profile=$2 dir=${2%/*} base=${2##*/}
case $3 in
--switch-generation)
    [ -L "$dir/$base-$4-link" ] || exit 1
    ln -sfn "$base-$4-link" "$profile" ;;
--set)
    n=0
    for link in "$dir/$base"-*-link; do
        m=${link#"$dir/$base-"} m=${m%-link}
        [ "$m" -gt "$n" ] && n=$m
    done
    n=$((n + 1))
    ln -s "$4" "$dir/$base-$n-link"
    ln -sfn "$base-$n-link" "$profile" ;;
*) exit 2 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(
                &nix_env,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
            NIX_ENV.with(|p| *p.borrow_mut() = nix_env.into());

            let profile = profile.to_str().unwrap().to_owned();
            Self { dir, profile }
        }

        fn store(&self, n: u64) -> PathBuf {
            self.dir.path().join(format!("store-{n}"))
        }

        fn before(&self) -> Before {
            Before {
                profile: std::fs::canonicalize(&self.profile).ok(),
                generation: profile_generation(&self.profile),
                system: None,
            }
        }

        fn generations(&self) -> Vec<u64> {
            super::super::discover_generations(&self.profile)
                .unwrap()
                .iter()
                .map(|g| g.number)
                .collect()
        }
    }

    #[test]
    fn rolling_back_switches_generations_without_adding_one() {
        let fake = FakeProfile::new();
        let before = fake.before();
        assert_eq!(before.generation, Some(3));

        switch_generation(&fake.profile, 2).unwrap();
        assert_eq!(profile_generation(&fake.profile), Some(2));
        // Rolling back again walks further back.
        switch_generation(&fake.profile, 1).unwrap();
        assert_eq!(profile_generation(&fake.profile), Some(1));

        // The activation failed: the profile goes back to generation 3.
        restore_profile(&fake.profile, &before);
        assert_eq!(profile_generation(&fake.profile), Some(3));
        assert_eq!(fake.generations(), [1, 2, 3]);
    }

    #[test]
    fn a_failed_switch_goes_back_without_adding_a_generation() {
        let fake = FakeProfile::new();
        let before = fake.before();

        set_profile(&fake.profile, &fake.store(4)).unwrap();
        assert_eq!(profile_generation(&fake.profile), Some(4));

        restore_profile(&fake.profile, &before);
        assert_eq!(profile_generation(&fake.profile), Some(3));
        assert_eq!(
            std::fs::canonicalize(&fake.profile).unwrap(),
            fake.store(3).canonicalize().unwrap()
        );
        // The failed generation is kept, as nixos-rebuild does; no
        // generation was added to go back.
        assert_eq!(fake.generations(), [1, 2, 3, 4]);
    }

    #[test]
    fn ekaos_toplevels_use_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ekaos-switch-version"), "1\n").unwrap();
        assert_eq!(switcher_for(dir.path()).unwrap(), Switcher::Engine);
    }

    #[test]
    fn toplevels_without_a_contract_use_their_own_switcher() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(switcher_for(dir.path()).unwrap(), Switcher::Legacy);
    }

    #[test]
    fn unknown_contracts_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ekaos-switch-version"), "99\n").unwrap();
        let err = switcher_for(dir.path()).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported ekaos switch contract")
        );
    }

    #[test]
    fn specialisations_resolve_under_the_generation() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(target(dir.path(), None).unwrap(), dir.path());
        assert!(target(dir.path(), Some("gpu")).is_err());
        std::fs::create_dir_all(dir.path().join("specialisation/gpu")).unwrap();
        assert_eq!(
            target(dir.path(), Some("gpu")).unwrap(),
            dir.path().join("specialisation/gpu")
        );
    }
}
