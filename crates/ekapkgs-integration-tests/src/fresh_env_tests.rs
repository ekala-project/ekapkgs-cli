//! Cold-path tests: the `ekapkgs` client against a fresh store whose only
//! source of the fixture is a signed `file://` cache. See
//! `ekapkgs_integration_tests::fresh_env`.
//!
//! These need a real nix and skip without one (or with
//! `EKAPKGS_SKIP_REAL_NIX=1`).

use ekapkgs_integration_tests::fresh_env::{FreshEnv, valid_in_host_store};
use ekapkgs_integration_tests::require_real_nix;

#[test]
fn each_environment_starts_with_an_empty_store() {
    require_real_nix!();

    let first = FreshEnv::new();
    assert!(first.fresh_store_paths().is_empty());
    first.build(&["--no-link"]).assert_success("ekapkgs build");
    let realized = first.fresh_store_paths();
    for path in first.closure() {
        assert!(realized.iter().any(|p| p == path), "{path} not realized");
    }

    // A second environment, created while the first one's store is full,
    // starts empty and has its own out-paths.
    let second = FreshEnv::new();
    assert!(
        second.fresh_store_paths().is_empty(),
        "second store not empty: {:?}",
        second.fresh_store_paths()
    );
    assert_ne!(first.out_path(), second.out_path());
    assert_ne!(first.store_uri(), second.store_uri());
    assert!(!second.valid_in_fresh_store(first.out_path()));
}

#[test]
fn cold_build_matches_nix_build() {
    require_real_nix!();

    // Same salt, so the same out-paths, but separate fresh stores: both
    // builds start cold.
    let nix_env = FreshEnv::new();
    let ekapkgs_env = FreshEnv::builder().salt(nix_env.salt()).build();
    assert_eq!(nix_env.out_path(), ekapkgs_env.out_path());

    let args = ["--no-link", "--print-out-paths"];
    let nix = nix_env.nix_build(&args);
    let ekapkgs = ekapkgs_env.build(&args);
    nix.assert_success("nix build");
    ekapkgs.assert_success("ekapkgs build");

    assert_eq!(ekapkgs.code, nix.code);
    assert_eq!(ekapkgs.stdout_str(), nix.stdout_str());
    assert_eq!(
        ekapkgs.stdout_str(),
        format!("{}\n", ekapkgs_env.out_path())
    );
    for path in ekapkgs_env.closure() {
        assert!(ekapkgs_env.valid_in_fresh_store(path), "{path} not valid");
    }
}

#[test]
fn cold_run_and_shell_see_the_whole_closure() {
    require_real_nix!();

    let env = FreshEnv::new();
    // With no arguments the fixture reads a file from its dependency.
    let run = env.run_fixture(&[]);
    run.assert_success("ekapkgs run");
    assert_eq!(run.stdout_str(), format!("{}\n", env.greeting()));

    let env = FreshEnv::new();
    let shell = env.shell(&["ekapkgs-fixture", "a b"]);
    shell.assert_success("ekapkgs shell");
    assert_eq!(shell.stdout_str(), "[a b]\n");
    for path in env.closure() {
        assert!(env.valid_in_fresh_store(path), "{path} not valid");
    }
}

#[test]
fn host_store_is_not_mutated() {
    require_real_nix!();

    let env = FreshEnv::new();
    for path in env.closure() {
        assert!(!valid_in_host_store(path), "{path} in host store before");
    }
    env.build(&["--no-link"]).assert_success("ekapkgs build");
    for path in env.closure() {
        assert!(env.valid_in_fresh_store(path), "{path} not in fresh store");
        assert!(!valid_in_host_store(path), "{path} leaked into host store");
    }
}

#[test]
fn cache_is_the_only_substituter() {
    require_real_nix!();

    let env = FreshEnv::new();
    let show = |key: &str| {
        let out = env.run_nix(&["config", "show", key]);
        out.assert_success("nix config show");
        out.stdout_str().trim().to_owned()
    };
    // `extra-substituters` from any config would show up here too.
    assert_eq!(show("substituters"), env.cache_url());
    assert_eq!(
        show("trusted-public-keys").split_whitespace().count(),
        1,
        "only the environment's own key is trusted"
    );

    // Without the fixture in the cache nothing else can supply it, and the
    // fixture refuses to build.
    let env = FreshEnv::builder().unpushed().build();
    let out = env.build(&["--no-link"]);
    assert!(!out.success(), "build succeeded without the cache");
    for path in env.closure() {
        assert!(!env.valid_in_fresh_store(path));
    }
}

#[test]
fn negotiated_cold_build_fetches_the_closure() {
    require_real_nix!();

    // nix has no substituter here, so only ekapkgs' negotiation with the
    // server can bring the outputs in.
    let env = FreshEnv::builder().negotiated().build();
    assert!(env.server_url().is_some());
    let out = env.build(&["--no-link", "--print-out-paths"]);
    out.assert_success("negotiated ekapkgs build");
    assert_eq!(out.stdout_str(), format!("{}\n", env.out_path()));
    for path in env.closure() {
        assert!(env.valid_in_fresh_store(path), "{path} not valid");
    }

    // The same build through plain nix fails: the server is not a nix
    // substituter in this environment.
    let env = FreshEnv::builder().negotiated().build();
    let out = env.nix_build(&["--no-link"]);
    assert!(
        !out.success(),
        "plain nix build found the outputs somewhere"
    );
}
