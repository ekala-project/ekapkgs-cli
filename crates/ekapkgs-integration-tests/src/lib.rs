//! Support code for the ekapkgs integration tests.
//!
//! - [`mock_nix`]: a fake `nix` that logs its argv, for testing dispatch and argument routing
//!   without a real nix.
//! - [`serve`]: an `ekapkgs-serve` process over a filesystem cache.

pub mod mock_nix;
pub mod serve;

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
