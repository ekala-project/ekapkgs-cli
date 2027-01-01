//! Support code for the ekapkgs integration tests.
//!
//! - [`mock_nix`]: a fake `nix` that logs its argv, for testing dispatch and argument routing
//!   without a real nix.
//! - [`fresh_env`]: a fresh root store fed by a signed `file://` cache, for cold-path tests against
//!   a real nix.
//! - [`serve`]: an `ekapkgs-serve` process over a filesystem cache.
//!
//! Tests that need a real nix call [`require_real_nix!`] first. It skips the
//! test, with one line on stderr, when nix is missing or
//! `EKAPKGS_SKIP_REAL_NIX=1` is set.

pub mod fresh_env;
pub mod mock_nix;
pub mod serve;

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set to `1` to skip every test that needs a real nix.
pub const SKIP_REAL_NIX_ENV: &str = "EKAPKGS_SKIP_REAL_NIX";

/// The workspace root.
pub fn workspace_root() -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // crates/
    path.pop(); // workspace root
    path
}

/// `crates/ekapkgs-integration-tests/fixtures`.
pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// Path of a workspace binary built by `cargo build`.
///
/// The binaries live in other crates, so cargo does not build them for this
/// crate's tests. CI runs `cargo build --workspace` first.
pub fn cargo_bin(name: &str) -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| workspace_root().join("target"), PathBuf::from);
    let path = target.join("debug").join(name);
    assert!(
        path.exists(),
        "{} not found; run `cargo build --workspace` first",
        path.display()
    );
    path
}

/// Why tests that need a real nix can't run here, if they can't.
pub fn real_nix_unavailable() -> Option<String> {
    if std::env::var_os(SKIP_REAL_NIX_ENV).is_some_and(|v| v == "1") {
        return Some(format!("{SKIP_REAL_NIX_ENV}=1"));
    }
    match Command::new("nix")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(format!("`nix --version` exited with {}", out.status)),
        Err(e) => Some(format!("no `nix` on PATH ({e})")),
    }
}

/// Write the skip line for the current test.
///
/// Writes to the stderr handle directly: libtest captures `eprintln!` and
/// shows it only for failing tests, and a skip must be visible.
pub fn report_skip(reason: &str) {
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("<unknown test>");
    let _ = writeln!(
        std::io::stderr().lock(),
        "SKIP {test}: needs a real nix, skipped: {reason}"
    );
}

/// Return from the current test, with a skip line, unless a real nix is
/// available.
#[macro_export]
macro_rules! require_real_nix {
    () => {
        if let Some(reason) = $crate::real_nix_unavailable() {
            $crate::report_skip(&reason);
            return;
        }
    };
}

/// Make every directory under `path` writable, so the tree can be removed.
///
/// Nix makes store directories read-only, which stops `TempDir` from
/// deleting a store it created.
pub fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mut perms = meta.permissions();
    perms.set_mode(perms.mode() | 0o700);
    let _ = std::fs::set_permissions(path, perms);
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}

/// A finished (or killed) child process.
#[derive(Debug)]
pub struct Outcome {
    /// Exit code; `None` if a signal ended it or it timed out.
    pub code: Option<i32>,
    /// Whether it was killed for running past the timeout.
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Outcome {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Panic with the full output unless the process exited 0.
    #[track_caller]
    pub fn assert_success(&self, what: &str) -> &Self {
        assert!(
            self.success(),
            "{what} failed (code {:?}, timed out: {})\n--- stdout\n{}\n--- stderr\n{}",
            self.code,
            self.timed_out,
            self.stdout_str(),
            self.stderr
        );
        self
    }
}

/// Run `cmd` with stdin from `/dev/null`, killing it after `timeout`.
pub fn run(cmd: &mut Command, timeout: Duration) -> Outcome {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {cmd:?}: {e}"));

    // Drain both pipes on threads so a chatty child can't block on a full
    // pipe while we wait for it.
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for child") {
            break status;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            break child.wait().expect("wait for killed child");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    Outcome {
        code: if timed_out { None } else { status.code() },
        timed_out,
        stdout: out.join().expect("stdout reader"),
        stderr: String::from_utf8_lossy(&err.join().expect("stderr reader")).into_owned(),
    }
}

/// A command with a cleared environment and a private home.
///
/// Sets only `PATH`, `HOME` and the `XDG_*` directories (all under `home`),
/// so no `EKAPKGS_*` override, user config or nix config from the caller
/// leaks in.
pub fn isolated_command(program: impl AsRef<OsStr>, home: &Path, path: &OsStr) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", home.join("run"));
    cmd
}
