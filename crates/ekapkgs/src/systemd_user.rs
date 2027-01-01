//! Helpers for running `systemctl --user`.

use std::collections::HashMap;
use std::process::{Command, ExitStatus, Stdio};

fn systemctl(args: &[&str]) -> Command {
    let mut cmd = Command::new("systemctl");
    cmd.arg("--user").args(args);
    cmd
}

/// Run `systemctl --user <args>` with its output discarded; `true` when it
/// exits successfully.
pub fn run(args: &[&str]) -> bool {
    systemctl(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run `systemctl --user <args>` with its output going to the terminal.
pub fn run_inherited(args: &[&str]) -> std::io::Result<ExitStatus> {
    systemctl(args).status()
}

/// Whether `unit` is active in the user manager.
pub fn is_active(unit: &str) -> bool {
    run(&["is-active", "--quiet", unit])
}

/// Read `props` of `unit` with `systemctl --user show`, or `None` when
/// systemctl cannot be run or fails.
pub fn show(unit: &str, props: &[&str]) -> Option<HashMap<String, String>> {
    let out = systemctl(&["show", unit, "-p", &props.join(",")])
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
    )
}

/// Runtime state of a user service.
#[derive(serde::Serialize)]
pub struct ServiceStatus {
    pub name: String,
    pub active_state: String,
    pub pid: Option<u32>,
}

/// Query the `ActiveState` and `MainPID` of `<name>.service`.
pub fn service_status(name: &str) -> ServiceStatus {
    let props = show(&format!("{name}.service"), &["ActiveState", "MainPID"]);
    let prop = |key: &str| props.as_ref().and_then(|p| p.get(key));
    ServiceStatus {
        name: name.to_owned(),
        active_state: prop("ActiveState").map_or_else(|| "unknown".to_owned(), Clone::clone),
        pid: prop("MainPID")
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&p| p > 0),
    }
}

/// Whether a unit with base name `base` (the file name without its unit
/// suffix) belongs to the logical service `svc`: it is `svc` itself or a
/// companion such as `svc-ssh`.
pub fn owned_by(base: &str, svc: &str) -> bool {
    base.strip_prefix(svc)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_by_matches_service_and_companions() {
        assert!(owned_by("gpg-agent", "gpg-agent"));
        assert!(owned_by("gpg-agent-ssh", "gpg-agent"));
        assert!(!owned_by("gpg-agentx", "gpg-agent"));
        assert!(!owned_by("gpg", "gpg-agent"));
        assert!(!owned_by("other", "gpg-agent"));
    }
}
