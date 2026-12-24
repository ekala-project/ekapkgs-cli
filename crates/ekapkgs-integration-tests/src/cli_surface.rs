//! The CLI surface of every `ekapkgs` verb, against the mock `nix`.
//!
//! One [`Row`] per verb records, as goldens, what happens for a bare
//! invocation and for an unknown flag. Changing a verb's behavior means
//! changing its row, so the change shows up in review. The verb list comes
//! from `ekapkgs --help` (clap's own list), so a new verb without a row
//! fails `every_verb_has_a_row`.
//!
//! Everything runs under the mock with a cleared environment, a private
//! home, stdin from `/dev/null`, no TTY and no network: no real nix needed.

use ekapkgs_integration_tests::mock_nix::{DEFAULT_OUT_PATH, MockNix};
use ekapkgs_integration_tests::serve::Serve;

/// An argument no verb accepts.
const UNKNOWN_FLAG: &str = "--zz-unknown-flag";

/// What a verb does when run with nothing else on the command line.
#[derive(Debug)]
enum Bare {
    /// clap rejects it: exit 2, usage on stderr, nix never runs.
    Usage,
    /// It runs. `nix` is the last nix invocation, if it is pinned.
    Runs {
        code: i32,
        nix: Option<&'static [&'static str]>,
    },
}

/// What happens to [`UNKNOWN_FLAG`] after the verb's required arguments.
#[derive(Debug)]
enum Flag {
    /// clap rejects it: exit 2, nix never runs.
    Rejected,
    /// Passed through; `nix` is the last nix invocation.
    Forwarded {
        code: i32,
        nix: &'static [&'static str],
    },
    /// Accepted without reaching nix under the mock (exit `code`).
    Accepted { code: i32 },
}

struct Row {
    verb: &'static str,
    bare: Bare,
    /// Arguments that satisfy the verb's required arguments.
    args: &'static [&'static str],
    flag: Flag,
}

const fn group(verb: &'static str) -> Row {
    Row {
        verb,
        bare: Bare::Usage,
        args: &[],
        flag: Flag::Rejected,
    }
}

/// The goldens. Keep in the order of `ekapkgs --help`.
const ROWS: &[Row] = &[
    Row {
        verb: "build",
        bare: Bare::Runs {
            code: 0,
            nix: Some(&["build", ".", "--log-format", "internal-json"]),
        },
        args: &["x"],
        flag: Flag::Forwarded {
            code: 0,
            nix: &["build", "x", UNKNOWN_FLAG, "--log-format", "internal-json"],
        },
    },
    Row {
        verb: "run",
        bare: Bare::Runs {
            code: 0,
            nix: Some(&["run", "."]),
        },
        args: &["x"],
        // Everything after the installable goes to the program.
        flag: Flag::Forwarded {
            code: 0,
            nix: &["run", "x", "--", UNKNOWN_FLAG],
        },
    },
    Row {
        verb: "shell",
        bare: Bare::Usage,
        args: &["x"],
        // nix flags go after `--`.
        flag: Flag::Rejected,
    },
    Row {
        verb: "develop",
        bare: Bare::Runs {
            code: 0,
            nix: Some(&["develop", "."]),
        },
        args: &["x"],
        flag: Flag::Forwarded {
            code: 0,
            nix: &["develop", "x", UNKNOWN_FLAG],
        },
    },
    group("cache"),
    group("closure"),
    Row {
        verb: "deploy",
        bare: Bare::Usage,
        args: &["x", "--target-host", "h"],
        flag: Flag::Rejected,
    },
    group("lease"),
    group("flake"),
    group("registry"),
    group("store"),
    Row {
        verb: "log",
        bare: Bare::Usage,
        args: &["x"],
        flag: Flag::Rejected,
    },
    Row {
        verb: "dry-run",
        bare: Bare::Usage,
        args: &["x"],
        flag: Flag::Forwarded {
            code: 0,
            nix: &["build", "x", "--dry-run", UNKNOWN_FLAG],
        },
    },
    group("home"),
    group("system"),
    group("search"),
    group("env"),
    group("status"),
    Row {
        verb: "doctor",
        // Its checks shell out to nix; which ones is not pinned here.
        bare: Bare::Runs { code: 0, nix: None },
        args: &[],
        flag: Flag::Rejected,
    },
    Row {
        verb: "substituter",
        // No cache configured: fails before binding a port.
        bare: Bare::Runs { code: 1, nix: None },
        args: &[],
        flag: Flag::Rejected,
    },
    Row {
        verb: "wtf",
        bare: Bare::Usage,
        args: &["x"],
        // The flag is for the program wtf finds; the mock finds none.
        flag: Flag::Accepted { code: 1 },
    },
    group("template"),
    group("fuse"),
    Row {
        verb: "try",
        bare: Bare::Usage,
        args: &["x"],
        flag: Flag::Rejected,
    },
    Row {
        verb: "completions",
        bare: Bare::Usage,
        args: &["bash"],
        flag: Flag::Rejected,
    },
];

/// The verbs `ekapkgs --help` lists, with their one-line descriptions.
fn listed_verbs(mock: &MockNix) -> Vec<(String, String)> {
    let out = mock.run(&["--help"]);
    out.assert_success("ekapkgs --help");
    out.stdout_str()
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let (verb, about) = l.trim().split_once(char::is_whitespace)?;
            Some((verb.to_owned(), about.trim().to_owned()))
        })
        .filter(|(verb, _)| verb != "help")
        .collect()
}

#[test]
fn every_verb_has_a_row() {
    let mock = MockNix::new();
    let listed: Vec<String> = listed_verbs(&mock).into_iter().map(|(v, _)| v).collect();
    let rows: Vec<String> = ROWS.iter().map(|r| r.verb.to_owned()).collect();
    assert_eq!(
        listed, rows,
        "ROWS must list exactly the verbs in `ekapkgs --help`, in the same order"
    );
}

#[test]
fn bare_invocations() {
    let mock = MockNix::new();
    let mut failures = Vec::new();
    for row in ROWS {
        let out = mock.run(&[row.verb]);
        let spawned = mock.invocations();
        let problem = match row.bare {
            Bare::Usage => {
                let usage = format!("Usage: ekapkgs {}", row.verb);
                (out.code != Some(2) || !out.stderr.contains(&usage) || !spawned.is_empty())
                    .then(|| "expected exit 2 with usage and no nix".to_owned())
            },
            Bare::Runs { code, nix } => {
                let last_ok = nix.is_none_or(|nix| spawned.last().is_some_and(|l| l == nix));
                (out.code != Some(code) || !last_ok)
                    .then(|| format!("expected exit {code}, last nix {nix:?}"))
            },
        };
        if let Some(problem) = problem {
            failures.push(format!(
                "`ekapkgs {}`: {problem}; got exit {:?}, nix {spawned:?}\n{}",
                row.verb, out.code, out.stderr
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn unknown_flags() {
    let mock = MockNix::new();
    let mut failures = Vec::new();
    for row in ROWS {
        let mut args = vec![row.verb];
        args.extend_from_slice(row.args);
        args.push(UNKNOWN_FLAG);
        let out = mock.run(&args);
        let spawned = mock.invocations();
        let problem = match row.flag {
            Flag::Rejected => {
                let named = out
                    .stderr
                    .contains(&format!("unexpected argument '{UNKNOWN_FLAG}'"));
                (out.code != Some(2) || !named || !spawned.is_empty())
                    .then(|| "expected exit 2 naming the flag, and no nix".to_owned())
            },
            Flag::Forwarded { code, nix } => {
                let last_ok = spawned.last().is_some_and(|l| l == nix);
                (out.code != Some(code) || !last_ok)
                    .then(|| format!("expected exit {code}, last nix {nix:?}"))
            },
            Flag::Accepted { code } => {
                let leaked = spawned.iter().flatten().any(|a| a == UNKNOWN_FLAG);
                (out.code != Some(code) || leaked)
                    .then(|| format!("expected exit {code} with the flag kept from nix"))
            },
        };
        if let Some(problem) = problem {
            failures.push(format!(
                "`ekapkgs {}`: {problem}; got exit {:?}, nix {spawned:?}\n{}",
                args.join(" "),
                out.code,
                out.stderr
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn help_for_every_verb() {
    let mock = MockNix::new();
    for (verb, about) in listed_verbs(&mock) {
        let long = mock.run(&[&verb, "--help"]);
        long.assert_success(&format!("ekapkgs {verb} --help"));
        let text = long.stdout_str();
        assert!(
            text.contains(&format!("Usage: ekapkgs {verb}")),
            "`ekapkgs {verb} --help` has no usage line:\n{text}"
        );
        assert!(
            text.contains(about.trim_end_matches('.')),
            "`ekapkgs {verb} --help` lacks its description {about:?}:\n{text}"
        );
        assert!(mock.invocations().is_empty(), "`{verb} --help` ran nix");

        let help = mock.run(&["help", &verb]);
        help.assert_success(&format!("ekapkgs help {verb}"));
        assert_eq!(
            help.stdout_str(),
            text,
            "`ekapkgs help {verb}` differs from `ekapkgs {verb} --help`"
        );
    }
}

#[test]
fn top_level_help_and_bare_invocation() {
    let mock = MockNix::new();
    let help = mock.run(&["--help"]);
    help.assert_success("ekapkgs --help");
    for row in ROWS {
        assert!(
            help.stdout_str()
                .lines()
                .any(|l| l.trim_start().starts_with(&format!("{} ", row.verb))),
            "`ekapkgs --help` does not list `{}`",
            row.verb
        );
    }

    let bare = mock.run(&[]);
    assert_eq!(bare.code, Some(2));
    assert!(bare.stderr.contains("Usage: ekapkgs [OPTIONS] <COMMAND>"));
    assert!(mock.invocations().is_empty());
}

#[test]
fn unknown_verb_is_rejected_without_running_nix() {
    let mock = MockNix::new();
    let out = mock.run(&["frobnicate"]);
    assert_eq!(out.code, Some(2));
    assert!(
        out.stderr.contains("unrecognized subcommand 'frobnicate'"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("--help"),
        "not actionable: {}",
        out.stderr
    );
    assert!(mock.invocations().is_empty());
}

#[test]
fn failing_nix_fails_the_verb() {
    let mock = MockNix::failing();
    let build = mock.run(&["build", "x"]);
    assert_eq!(build.code, Some(1));
    assert!(
        build.stderr.contains("mock nix failure"),
        "{}",
        build.stderr
    );

    // `run` execs nix, so nix's exit code is ekapkgs' exit code.
    let run = mock.run(&["run", "x"]);
    assert_eq!(run.code, Some(1));
    assert_eq!(mock.invocations(), vec![vec!["run", "x"]]);
}

/// With a cache configured, `ekapkgs run` evaluates and queries the store
/// before handing off. The program's arguments reach only the final
/// `nix run`.
#[test]
fn run_args_reach_only_the_terminal_invocation() {
    let server = Serve::empty();

    let mock = MockNix::new();
    mock.write_client_config(&server.client_config());
    let program_args = ["--flag", "-v", "a b", "--", "$HOME"];
    let mut args = vec!["run", "x", "--"];
    args.extend_from_slice(&program_args);
    let out = mock.run(&args);
    out.assert_success("ekapkgs run");

    let spawned = mock.invocations();
    let (last, before) = spawned.split_last().expect("nix ran");
    let mut expected = vec!["run", "x", "--"];
    expected.extend_from_slice(&program_args);
    assert_eq!(last, &expected);
    assert!(
        before
            .iter()
            .any(|argv| argv.first().is_some_and(|a| a == "derivation")),
        "the negotiated path did not run (no evaluation): {spawned:?}"
    );
    for argv in before {
        for arg in program_args {
            assert!(
                !argv.iter().any(|a| a == arg),
                "program argument {arg:?} leaked into `nix {}`",
                argv.join(" ")
            );
        }
    }
    assert!(
        before
            .iter()
            .any(|argv| argv.iter().any(|a| a == DEFAULT_OUT_PATH)),
        "the local store was never queried: {spawned:?}"
    );
}
