//! A fake `nix` that records how ekapkgs calls it.
//!
//! [`MockNix`] puts `fixtures/mock-nix.sh` on a private `PATH` as `nix`
//! (by symlink: writing an executable that parallel tests then exec can fail
//! with `ETXTBSY`) and runs the `ekapkgs` binary with a cleared environment,
//! a private home, stdin from `/dev/null` and no other programs on `PATH`.
//! Every nix invocation lands in a log that [`MockNix::invocations`] reads.
//!
//! The mock answers the queries ekapkgs makes before handing off to nix
//! (`build --dry-run --json`, `derivation show`, `path-info`) from
//! [`MockNix::out_path`], [`MockNix::drv_path`] and [`MockNix::have`]. It
//! does not emulate nix beyond that; the parity tests cover real nix.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

use crate::{Outcome, cargo_bin, fixtures_dir, isolated_command};

/// Output path the mock reports unless told otherwise.
pub const DEFAULT_OUT_PATH: &str = "/nix/store/00000000000000000000000000000000-mock";
/// `.drv` path the mock reports unless told otherwise.
pub const DEFAULT_DRV_PATH: &str = "/nix/store/11111111111111111111111111111111-mock.drv";

/// How long one `ekapkgs` run may take before it is killed.
const TIMEOUT: Duration = Duration::from_secs(20);

/// A private environment with the mock `nix` on `PATH`.
pub struct MockNix {
    dir: TempDir,
    env: Vec<(String, String)>,
}

impl MockNix {
    /// A mock that answers queries and exits 0 for everything else.
    pub fn new() -> Self {
        Self::with_script("mock-nix.sh")
    }

    /// A mock that fails every command (exit 1, `error: mock nix failure`).
    pub fn failing() -> Self {
        Self::with_script("mock-nix-fail.sh")
    }

    fn with_script(script: &str) -> Self {
        let dir = TempDir::new().expect("create mock dir");
        for sub in ["bin", "home", "cwd"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::os::unix::fs::symlink(fixtures_dir().join(script), dir.path().join("bin/nix"))
            .expect("link mock nix");
        std::fs::write(dir.path().join("nix.log"), "").unwrap();
        Self {
            dir,
            env: Vec::new(),
        }
    }

    /// Set the output path the mock reports.
    pub fn out_path(self, path: &str) -> Self {
        self.var("MOCK_NIX_OUT_PATH", path)
    }

    /// Set the `.drv` path the mock reports.
    pub fn drv_path(self, path: &str) -> Self {
        self.var("MOCK_NIX_DRV_PATH", path)
    }

    /// Store paths `nix path-info` reports as valid.
    pub fn have(self, paths: &[&str]) -> Self {
        self.var("MOCK_NIX_HAVE", &paths.join(" "))
    }

    fn var(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// The private home directory (`HOME`, with `XDG_*` under it).
    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// The working directory `ekapkgs` runs in.
    pub fn cwd(&self) -> PathBuf {
        self.dir.path().join("cwd")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.path().join("nix.log")
    }

    /// Write the client's `config.toml`.
    pub fn write_client_config(&self, toml: &str) {
        let dir = self.home().join(".config/ekapkgs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), toml).unwrap();
    }

    /// `ekapkgs ARGS...` in the private environment.
    pub fn command(&self, args: &[&str]) -> Command {
        let path = OsString::from(self.dir.path().join("bin"));
        let mut cmd = isolated_command(cargo_bin("ekapkgs"), &self.home(), &path);
        cmd.args(args)
            .current_dir(self.cwd())
            .env("MOCK_NIX_LOG", self.log_path());
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Clear the log, then run `ekapkgs ARGS...`.
    pub fn run(&self, args: &[&str]) -> Outcome {
        std::fs::write(self.log_path(), "").unwrap();
        crate::run(&mut self.command(args), TIMEOUT)
    }

    /// Every nix invocation since the last [`run`](Self::run), as argv
    /// without the program name.
    pub fn invocations(&self) -> Vec<Vec<String>> {
        parse_log(&std::fs::read_to_string(self.log_path()).unwrap())
    }
}

impl Default for MockNix {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse the mock's log: one `MOCK\targ\targ...` line per invocation.
pub fn parse_log(log: &str) -> Vec<Vec<String>> {
    log.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            (fields.next() == Some("MOCK")).then(|| fields.map(str::to_owned).collect())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_lines() {
        let log = "MOCK\tbuild\tx\t--no-link\nMOCK\nnoise\nMOCK\trun\tx\t--\ta b\n";
        assert_eq!(
            parse_log(log),
            vec![
                vec!["build", "x", "--no-link"],
                vec![],
                vec!["run", "x", "--", "a b"],
            ]
        );
    }
}
