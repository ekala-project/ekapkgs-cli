# Testing

## Unit Tests

Inline in each crate. Run with:

```bash
cargo test --workspace
```

## Integration Tests

The `ekapkgs-integration-tests` crate (`crates/ekapkgs-integration-tests/`) holds four test targets and a support library (`src/lib.rs`). The binaries come from other crates, so run `cargo build --workspace` first; `cargo_bin` panics with that hint if one is missing.

```bash
cargo build --workspace
cargo test -p ekapkgs-integration-tests                     # everything
cargo test -p ekapkgs-integration-tests --test cli_surface  # one target
```

| Target | File | Needs real nix | Covers |
|---|---|---|---|
| `integration` | `src/integration.rs` | no | `ekapkgs-serve` gRPC and HTTP endpoints, with temp caches and keys/tokens generated on the fly |
| `cli_surface` | `src/cli_surface.rs` | no | every verb's bare invocation, unknown flag and help, against the mock nix; argv routing |
| `fresh_env` | `src/fresh_env_tests.rs` | yes | the client cold path in a fresh store: build/run/shell, host isolation, negotiated download |
| `parity` | `src/parity.rs` | yes | `ekapkgs run`/`shell`/`build` vs the `nix` commands they wrap: exit code and stdout |

Tests that need a real nix start with `require_real_nix!()`. Without a working `nix` on `PATH`, or with `EKAPKGS_SKIP_REAL_NIX=1`, they print one `SKIP <test>: ...` line to stderr and pass.

### Mock nix (`src/mock_nix.rs`)

`MockNix` symlinks `fixtures/mock-nix.sh` (or `mock-nix-fail.sh`) into a private bin dir as `nix` and runs `ekapkgs` with `env_clear`, a private `HOME`/`XDG_*`, stdin from `/dev/null`, and that bin dir as the whole `PATH` (so iets is never found). Every nix invocation is appended to a log; `invocations()` returns them as argv lists. The mock answers `build --dry-run --json`, `derivation show` and `path-info` from `MOCK_NIX_OUT_PATH`, `MOCK_NIX_DRV_PATH` and `MOCK_NIX_HAVE` (builder methods `out_path`, `drv_path`, `have`); anything else exits 0. Arguments must not contain tabs or newlines (the log format).

`cli_surface.rs` keeps one `Row` per verb with goldens for the bare invocation and an unknown flag. `every_verb_has_a_row` compares the rows to the `Commands:` list of `ekapkgs --help`, so a new verb fails until it gets a row. Changing a verb's CLI behavior means updating its row.

### Fresh environment (`src/fresh_env.rs`)

`FreshEnv::new()` creates, in one temp dir: a copy of the fixture flake `fixtures/flakes/closure` with a random salt; a `file://` cache holding its two outputs (`default`, which refers to `dep`), signed with a key generated for the environment; and a nix config (`NIX_CONF_DIR`, `NIX_USER_CONF_FILES`) whose store is `local?root=<dir>/fresh`, whose only substituter is that cache, and whose only trusted key is the environment's. Commands run with `env_clear`, a private home, the caller's `PATH` (real nix, and iets if installed), and a temp working directory.

- The fixture's derivations fail if built, so an output in the fresh store was substituted. The harness writes NARs and narinfos into the cache itself, then signs them with `nix store sign --store file://...`; out-paths are evaluated in a separate throwaway store. The host store is never touched, and needs no daemon or trusted-user rights.
- `Builder::salt` gives two environments the same out-paths; `pinned()` uses the checked-in `salt` file; `unpushed()` leaves the cache empty; `negotiated()` puts `ekapkgs-serve` (filesystem backend, same key) in front of the cache, writes the client `config.toml`, and gives nix no substituter, so only negotiation can deliver.
- `run` and `shell` execute programs from the fresh store, so nix bind-mounts `<dir>/fresh/nix/store` on `/nix/store` in an unprivileged user namespace. Hosts that deny that mount fail those cases with `mounting '.../fresh/nix/store' on '/nix/store': Permission denied`; on Ubuntu 24.04 (including GitHub's `ubuntu-latest`) set `kernel.apparmor_restrict_unprivileged_userns=0`, as CI's Test job does
- Helpers: `installable()`, `cache_url()`, `out_path()`, `closure()`, `greeting()`, `fresh_store_paths()`, `valid_in_fresh_store()`, `build`/`run_fixture`/`shell` and their `nix_*` baselines, and `nix()`/`ekapkgs()`/`command()` for anything else. `valid_in_host_store()` queries the caller's own store.
- Nix makes store directories read-only; `Drop` makes them writable so the temp dir can be removed.

The fixture builds without nixpkgs. The sandbox `/bin/sh` may have no `mkdir` or `chmod`, which is why the outputs are written into the cache instead of built.
