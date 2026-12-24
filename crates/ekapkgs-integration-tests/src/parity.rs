//! Parity oracle: `ekapkgs run`, `shell` and `build` must behave like the
//! `nix` commands they wrap.
//!
//! Each case runs `nix ARGS...` and the matching `ekapkgs ARGS...` in the
//! same [`FreshEnv`] (same environment, same working directory) and
//! requires equal exit codes and byte-identical stdout. stderr is not
//! compared: ekapkgs adds its own progress and log lines there.
//!
//! The fixture uses the checked-in salt and lockfile, so out-paths are the
//! same on every run. Each environment is warmed (the fixture substituted)
//! before comparing; see [`warm`].
//!
//! That arguments after `--` reach only the final nix invocation, and never
//! the evaluation ekapkgs does first, is checked against the mock's argv
//! log in `cli_surface::run_args_reach_only_the_terminal_invocation`.
//!
//! These need a real nix and skip without one (or with
//! `EKAPKGS_SKIP_REAL_NIX=1`).

use std::path::Path;

use ekapkgs_integration_tests::fresh_env::FreshEnv;
use ekapkgs_integration_tests::{Outcome, cargo_bin, require_real_nix};

/// A warmed environment with the pinned fixture.
///
/// Warming substitutes the closure first. Otherwise the first command of a
/// pair would substitute and the second would not, and anything that
/// differs on that account (timing, progress, a fetch failing) is not what
/// these cases are about. Cold behavior is covered by the `fresh_env` tests.
fn warm() -> FreshEnv {
    let env = FreshEnv::builder().pinned().build();
    let installable = env.installable();
    env.run_nix(&["build", "--no-link", installable.as_str()])
        .assert_success("warm the fixture");
    env
}

/// `Err` describing the difference, if `ekapkgs` did not match `nix`.
fn compare(nix: &Outcome, ekapkgs: &Outcome) -> Result<(), String> {
    let mut diffs = Vec::new();
    if nix.code != ekapkgs.code {
        diffs.push(format!(
            "exit code: nix {:?}, ekapkgs {:?}",
            nix.code, ekapkgs.code
        ));
    }
    if nix.stdout != ekapkgs.stdout {
        diffs.push(format!(
            "stdout:\n--- nix\n{}\n--- ekapkgs\n{}",
            nix.stdout_str(),
            ekapkgs.stdout_str()
        ));
    }
    if diffs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{}\n--- nix stderr\n{}\n--- ekapkgs stderr\n{}",
            diffs.join("\n"),
            nix.stderr,
            ekapkgs.stderr
        ))
    }
}

/// Run `nix NIX_ARGS...` and `ekapkgs EKAPKGS_ARGS...` from `cwd` (or the
/// environment's temporary working directory) and require parity.
///
/// Returns nix's outcome, so the case can also check it did what it was
/// meant to: two identical failures would pass the comparison.
#[track_caller]
fn assert_parity(
    env: &FreshEnv,
    nix_args: &[&str],
    ekapkgs_args: &[&str],
    cwd: Option<&Path>,
) -> Outcome {
    let mut nix = env.nix(nix_args);
    let mut ekapkgs = env.ekapkgs(ekapkgs_args);
    if let Some(cwd) = cwd {
        nix.current_dir(cwd);
        ekapkgs.current_dir(cwd);
    }
    let nix = env.run(&mut nix);
    let ekapkgs = env.run(&mut ekapkgs);
    if let Err(diff) = compare(&nix, &ekapkgs) {
        panic!("`nix {nix_args:?}` vs `ekapkgs {ekapkgs_args:?}`:\n{diff}");
    }
    nix
}

/// `VERB <installable> TAIL...`
fn with_installable<'a>(verb: &'a str, installable: &'a str, tail: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![verb, installable];
    args.extend_from_slice(tail);
    args
}

#[test]
fn run_with_spaces_and_special_characters() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    let args = with_installable(
        "run",
        &installable,
        &[
            "--",
            "a b",
            "",
            "  padded  ",
            "$HOME",
            "*",
            "'single'",
            "\"double\"",
            "semi;colon && echo no",
            "back\\slash",
            "ünïcødé",
        ],
    );
    let out = assert_parity(&env, &args, &args, None);
    out.assert_success("nix run");
    let expected: String = args[3..].iter().map(|a| format!("[{a}]\n")).collect();
    assert_eq!(out.stdout_str(), expected);
}

#[test]
fn run_passes_dash_arguments_after_double_dash_to_the_program() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    let args = with_installable(
        "run",
        &installable,
        &[
            "--",
            "--help",
            "-v",
            "--version",
            "-c",
            "--",
            "--zz-unknown",
        ],
    );
    let out = assert_parity(&env, &args, &args, None);
    out.assert_success("nix run");
    let expected: String = args[3..].iter().map(|a| format!("[{a}]\n")).collect();
    assert_eq!(out.stdout_str(), expected);
}

#[test]
fn run_without_installable_uses_the_flake_in_the_working_directory() {
    require_real_nix!();
    let env = warm();
    let flake = env.flake_dir();
    let out = assert_parity(&env, &["run"], &["run"], Some(&flake));
    out.assert_success("nix run");
    assert_eq!(out.stdout_str(), format!("{}\n", env.greeting()));
}

#[test]
fn build_without_installable_uses_the_flake_in_the_working_directory() {
    require_real_nix!();
    let env = warm();
    let flake = env.flake_dir();
    // Both create `result` in the flake directory and print nothing.
    assert_parity(&env, &["build"], &["build"], Some(&flake)).assert_success("nix build");
    let result = std::fs::read_link(flake.join("result")).expect("result symlink");
    assert_eq!(result, Path::new(env.out_path()));
}

#[test]
#[ignore = "known gap: clap rejects nix flags before an omitted installable (`ekapkgs build \
            --no-link`); `ekapkgs build . --no-link` works"]
fn build_flags_without_installable() {
    require_real_nix!();
    let env = warm();
    let flake = env.flake_dir();
    let args = ["build", "--no-link", "--print-out-paths"];
    assert_parity(&env, &args, &args, Some(&flake));
}

#[test]
fn build_no_link_print_out_paths() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    let args = with_installable("build", &installable, &["--no-link", "--print-out-paths"]);
    let out = assert_parity(&env, &args, &args, None);
    out.assert_success("nix build");
    assert_eq!(out.stdout_str(), format!("{}\n", env.out_path()));
}

#[test]
fn build_failure_exits_like_nix() {
    require_real_nix!();
    let env = warm();
    let missing = format!("path:{}#no-such-package", env.flake_dir().display());
    let args = ["build", missing.as_str(), "--no-link"];
    let out = assert_parity(&env, &args, &args, None);
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("no-such-package"), "{}", out.stderr);
}

#[test]
fn shell_command() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    // `ekapkgs shell` takes nix's flags after `--`.
    let nix = with_installable(
        "shell",
        &installable,
        &["-c", "ekapkgs-fixture", "a b", "-x"],
    );
    let ekapkgs = with_installable(
        "shell",
        &installable,
        &["--", "-c", "ekapkgs-fixture", "a b", "-x"],
    );
    let out = assert_parity(&env, &nix, &ekapkgs, None);
    out.assert_success("nix shell");
    assert_eq!(out.stdout_str(), "[a b]\n[-x]\n");
}

#[test]
fn shell_command_exit_code() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    let script = "echo out; exit 3";
    let nix = with_installable("shell", &installable, &["-c", "sh", "-c", script]);
    let ekapkgs = with_installable("shell", &installable, &["--", "-c", "sh", "-c", script]);
    let out = assert_parity(&env, &nix, &ekapkgs, None);
    assert_eq!(out.code, Some(3));
    assert_eq!(out.stdout_str(), "out\n");
}

/// The oracle itself: a wrapper that adds one line to stdout must fail it.
#[test]
fn oracle_catches_an_extra_stdout_line() {
    require_real_nix!();
    let env = warm();
    let installable = env.installable();
    let args = with_installable("run", &installable, &["--", "x"]);

    let nix = env.run_nix(&args);
    nix.assert_success("nix run");
    let honest = env.run_ekapkgs(&args);
    compare(&nix, &honest).expect("ekapkgs matches nix");

    let mut wrapped = env.command("/bin/sh");
    wrapped
        .args(["-c", "echo regression; exec \"$0\" \"$@\""])
        .arg(cargo_bin("ekapkgs"))
        .args(&args);
    let wrapped = env.run(&mut wrapped);
    assert!(
        compare(&nix, &wrapped).is_err(),
        "the oracle accepted an extra stdout line"
    );

    let mut exit_code = env.command("/bin/sh");
    exit_code
        .args(["-c", "\"$0\" \"$@\"; exit 7"])
        .arg(cargo_bin("ekapkgs"))
        .args(&args);
    let exit_code = env.run(&mut exit_code);
    assert!(
        compare(&nix, &exit_code).is_err(),
        "the oracle accepted a different exit code"
    );
}
