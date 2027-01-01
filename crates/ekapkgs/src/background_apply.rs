//! Debounced background apply via systemd transient timers.
//!
//! After package mutations, schedules a `home switch` with a 5-second delay.
//! Rapid-fire adds coalesce into a single build. If an apply is already
//! running, a flag is set so it re-schedules after completion.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn cache_dir() -> color_eyre::Result<PathBuf> {
    let dir = crate::dirs::cache_dir();
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Schedule a debounced background `home switch` via a systemd transient timer.
///
/// If a previous timer is pending, it is cancelled and replaced. If an apply
/// is currently running, an `apply-pending` flag is written so it re-runs
/// after completion.
pub fn schedule_home_apply() -> color_eyre::Result<()> {
    // Cancel any pending (not yet started) apply timer.
    crate::systemd_user::run(&["stop", "ekapkgs-home-apply.timer"]);

    // Check if an apply is currently running.
    if crate::systemd_user::is_active("ekapkgs-home-apply.service") {
        // An apply is running. Mark that we need a re-run after it finishes.
        let flag = cache_dir()?.join("apply-pending");
        std::fs::write(&flag, "")?;
        tracing::debug!("Apply already running, set apply-pending flag");
        return Ok(());
    }

    // Schedule a new apply in 5 seconds.
    let status = Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--unit=ekapkgs-home-apply",
            "--on-active=5s",
            "--timer-property=AccuracySec=1s",
        ])
        .arg("ekapkgs")
        .args(["home", "switch"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() => {
            tracing::debug!("Scheduled background home apply in 5s");
        },
        Ok(_) | Err(_) => {
            // systemd-run not available (e.g., not on a systemd system).
            // Silently skip — the apply will happen on next manual switch.
            tracing::debug!("Could not schedule background apply (no systemd?)");
        },
    }

    Ok(())
}

/// Check for and clear the `apply-pending` flag. Called after `home apply`
/// completes to determine if another apply should be scheduled.
pub fn check_and_clear_pending() -> color_eyre::Result<bool> {
    let flag = cache_dir()?.join("apply-pending");
    if flag.exists() {
        std::fs::remove_file(&flag)?;
        Ok(true)
    } else {
        Ok(false)
    }
}
