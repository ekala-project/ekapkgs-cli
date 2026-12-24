# Testing

## Unit Tests

Inline in each crate. Run with:

```bash
cargo test --workspace
```

## Integration Tests

The `ekapkgs-integration-tests` crate (`crates/ekapkgs-integration-tests/`) holds the test targets below and a support library (`src/lib.rs`). The binaries come from other crates, so run `cargo build --workspace` first; `cargo_bin` panics with that hint if one is missing.

```bash
cargo build --workspace
cargo test -p ekapkgs-integration-tests                     # everything
cargo test -p ekapkgs-integration-tests --test cli_surface  # one target
```

| Target | File | Covers |
|---|---|---|
| `integration` | `src/integration.rs` | `ekapkgs-serve` gRPC and HTTP endpoints, with temp caches and keys/tokens generated on the fly |
| `cli_surface` | `src/cli_surface.rs` | every verb's bare invocation, unknown flag and help, against the mock nix; argv routing |

### Mock nix (`src/mock_nix.rs`)

`MockNix` symlinks `fixtures/mock-nix.sh` (or `mock-nix-fail.sh`) into a private bin dir as `nix` and runs `ekapkgs` with `env_clear`, a private `HOME`/`XDG_*`, stdin from `/dev/null`, and that bin dir as the whole `PATH` (so iets is never found). Every nix invocation is appended to a log; `invocations()` returns them as argv lists. The mock answers `build --dry-run --json`, `derivation show` and `path-info` from `MOCK_NIX_OUT_PATH`, `MOCK_NIX_DRV_PATH` and `MOCK_NIX_HAVE` (builder methods `out_path`, `drv_path`, `have`); anything else exits 0. Arguments must not contain tabs or newlines (the log format).

`cli_surface.rs` keeps one `Row` per verb with goldens for the bare invocation and an unknown flag. `every_verb_has_a_row` compares the rows to the `Commands:` list of `ekapkgs --help`, so a new verb fails until it gets a row. Changing a verb's CLI behavior means updating its row.
