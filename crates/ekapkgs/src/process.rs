//! Running child processes whose output goes straight to the terminal.

use std::process::{Command, ExitStatus};

/// Exit code of a finished process, or 1 when it was killed by a signal.
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// Run `cmd` with inherited stdio and fail unless it exits successfully.
///
/// A spawn failure becomes `"{spawn_err}: {io error}"`; a non-zero exit
/// becomes `fail(exit_code)`.
pub fn run_checked(
    cmd: &mut Command,
    spawn_err: &str,
    fail: impl FnOnce(i32) -> String,
) -> color_eyre::Result<()> {
    let status = cmd
        .status()
        .map_err(|e| color_eyre::eyre::eyre!("{spawn_err}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(color_eyre::eyre::eyre!("{}", fail(exit_code(status))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_checked_reports_exit_code() {
        let err = run_checked(
            Command::new("sh").args(["-c", "exit 3"]),
            "failed to run sh",
            |code| format!("sh failed (exit {code})"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "sh failed (exit 3)");
    }

    #[test]
    fn run_checked_reports_spawn_failure() {
        let err = run_checked(
            &mut Command::new("/nonexistent/ekapkgs-test-binary"),
            "failed to run thing",
            |_| unreachable!(),
        )
        .unwrap_err();
        assert!(err.to_string().starts_with("failed to run thing: "));
    }

    #[test]
    fn run_checked_succeeds() {
        run_checked(
            &mut Command::new("true"),
            "failed to run true",
            |_| unreachable!(),
        )
        .unwrap();
    }
}
