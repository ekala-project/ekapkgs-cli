# Changelog

## Unreleased

### Client

- `build` and `run` default to `.` when no installable is given, like `nix build` and `nix run`; they required one (`develop` already defaulted to `.`)
- CAS pulls fetch chunks the server left out because of bloom filter false positives; the affected paths used to be skipped silently
  - A CAS pull that cannot rebuild every path reports it, so the remaining paths fall back to NAR streaming
  - Reassembled NARs are checked against `NarHash` in every form Nix writes (`sha256:` nix32, hex or base64, and SRI); nix32 hashes from `nix copy` always failed the check, and SRI hashes were not checked at all
- Logs go to stderr instead of stdout, so a command's output can be piped or redirected: `closure sbom > sbom.json` wrote a log line before the JSON, and `system build` printed logs before the store path
  - `-v` (debug), `-vv` (trace), `-q` (warn), `-qq` (error) and `-qqq` (off) set the log level; they were ignored. `-v` and `-vv` apply to ekapkgs' own crates, and `RUST_LOG` still overrides
  - Output is colored only when stdout and stderr are both terminals; `NO_COLOR` turns color off and `CLICOLOR_FORCE` turns it on
- `home packages list` and `system packages list` show provenance with `--provenance` instead of `--verbose`, which clashed with the global `--verbose` and made both commands panic
- A cache server can no longer write files outside the download staging directory. Every path entry from a negotiate response is checked before anything is written for it: the NAR `URL` must be `nar/<file>`, the store path and references must be valid store paths, and narinfo fields can't contain control characters. Before, an absolute or `../` URL from a hostile cache, or from anyone on a plain-HTTP link, wrote a file of its choosing, as root under `sudo ekapkgs system switch`
  - The `substituter` proxy refuses such entries instead of passing them on to Nix
- gRPC connects over TLS for `https://` caches, trusting the system certificate store (`SSL_CERT_FILE`, `/etc/ssl/certs`) and the bundled Mozilla roots. Before, negotiate, streaming and `cache status` failed against any `https://` cache, so gRPC only worked over plaintext `http://`
- `cache push` warns when it sends a token over plaintext HTTP, as `push --sources-only` already did
- `lease grant` and `lease connect` lend a machine's Nix builder to another machine for a fixed time, over iroh, without SSH or open ports
  - `lease grant` prints a one-time ticket; the borrower's builds run there as an untrusted Nix client in the sandbox
  - `lease connect -- <command>` runs the command with the lease as its builder; without a command it prints a `--builders` argument
  - `--relay` picks the relay servers (e.g. a self-hosted `iroh-relay`) and `--no-relay` turns them off; the ticket carries the lender's relays to the borrower
- `system prune-boot-entries` prunes kernels and initrds in `EFI/ekaos`, where the ekaos systemd-boot builder puts them; it only looked in `EFI/nixos`, which is still pruned too
  - Boot-counted entries (`nixos-generation-N+3-0.conf`) are recognised, so the default entry and its kernel are kept and old counted entries are removed
  - Entries and UKIs for named profiles in `system-profiles/` are matched against that profile's generations instead of the main `system` profile's
  - Files referenced by any surviving entry, including entries from other distributions, are kept; if no surviving entry references any file, nothing in `EFI/ekaos` or `EFI/nixos` is removed
- Evaluate with [iets](https://github.com/numtide/iets) when it is installed
  - `eval`, `build`, `derivation show`, `search`, `print-dev-env` and `develop` on local flakes run as `iets nix ...`; everything else still runs `nix`
  - `system`, `home` and `deploy` builds use `--print-out-paths` instead of `--json`, so they run on iets
  - `system` and `home` probe their default configuration with `nix eval --raw <installable>.type` instead of `--apply`, so the probe runs on iets
  - `template` prefetches source hashes with `iets prefetch`
- `cache add`, `cache remove` and the `cache auth` commands keep every key when they rewrite `config.toml`; they dropped `channel_input`, `channel_url`, `index_url` and `evaluator` from `[defaults]`
- `system rollback` switches the profile to the existing generation (`nix-env --switch-generation`), as `nixos-rebuild --rollback` does; it added a new generation holding the old system, so a second rollback went forward again
- A failed `system switch`/`boot` puts the profile back on the generation it was at instead of adding another generation; the failed generation is kept but no longer the default
- Units that had already failed before a `system switch` are still reported but no longer trigger the auto-rollback
- `config.toml` is written atomically with mode `0600` every time it is saved; an existing file kept its old mode, so a token could be saved world-readable
  - A symlinked `config.toml` stays a link and the file it points to is rewritten; a link into the Nix store (as home-manager makes) gives an error instead of being replaced
- `cache warm` evaluates against each lock with `--reference-lock-file --no-write-lock-file` instead of copying `flake.nix` and `nix/` to a temp directory, so flakes that use other files evaluate correctly
  - `evaluator = "auto" | "iets" | "nix"` under `[defaults]` in `config.toml` selects the evaluator (default `auto`); `EKAPKGS_EVALUATOR` overrides it
  - The Nix package wraps `ekapkgs` with iets on `PATH`, and the dev shell includes it
- Pre-rendered dev shell environments with child shell spawning for directory environments
  - Flake dev shells are rendered via `nix print-dev-env --json` and cached as sourceable scripts
  - Entering a directory with flake dev shells spawns a child shell with the full dev environment
  - Leaving the directory exits the child shell, returning to the parent
  - Environment re-renders automatically when manifest or flake files change
  - Packages-only manifests retain the existing lightweight PATH-only behavior
- `home rollback` command to revert to the previous home configuration generation
- `home generations` output now marks the current generation with `(current)`
- Auto-rollback on activation failure: `system switch` restores the previous profile and re-activates it; `home switch` re-activates the previous generation
  - Rollback failures now report the exit code and a manual recovery command instead of being silently discarded
- `deploy` prints a recovery command when remote activation fails
- `home services apply` reports which services failed to start instead of silently continuing
- Manifest writes are now atomic (write-then-rename) to prevent data loss on crash
- Manifest load-modify-save cycles are now protected by advisory file locking to prevent concurrent corruption
  - `env add/remove/flake-add/flake-remove/flake-pin` now use file locking consistent with home/system packages
- `flake update-diff` crash safety: backup persisted to `flake.lock.bak` on disk with Drop guard and startup recovery for SIGKILL/OOM/panic resilience
- `home/system packages add` installs to the nix profile before recording in the manifest, preventing manifest-profile desync on crash or install failure
- `home/system packages import` removes packages from the nix profile that are absent from the new manifest
- `env reload` resets the profile before rebuilding so packages removed from the manifest don't accumulate
- `build`, `log`, and `store gc` now return proper errors instead of calling `process::exit()` directly

- `wtf` command to find and run commands you don't have installed
  - Searches nixpkgs via `nix-locate` with fallback to the `nix-index-database` flake
  - Interactive package selection when multiple matches exist (auto-picks first in non-terminal)
- `closure docker` subcommand building layered Docker images from nix closures
  - Uses `dockerTools.streamLayeredImage` for efficient layered images
  - Auto-detects entrypoint from `meta.mainProgram`
  - Pipes into `docker load` by default or writes tarball with `--output`
  - Supports `--name`, `--tag`, `--entrypoint`, `--cmd` overrides
- `completions` command generating shell completions for bash, zsh, fish, elvish, powershell
- `registry list/add/remove/pin/unpin/resolve` commands for managing flake registries
- `closure sbom-diff` command comparing closures by package with CVE, license, and provenance change tracking
- `closure sbom` command generating CycloneDX 1.7 SBOMs with CPE/PURL/license/source-distribution metadata
  - Enriches components via `nix eval --apply` with recursive dependency walk for full closure metadata
  - Multi-output packages coalesced into single components with aggregated size
  - Source distribution URLs from `src.urls`/`src.url` with binary distribution detection
  - `nix:position` and `nix:output_path` properties on each component
  - Embedded package manifest support for ekaos system closures
- `search packages/options/files` commands with cached ZSTD-compressed indexes
- `system switch/boot/test/build/rollback/list-generations` commands replacing nixos-rebuild
  - `system prune-boot-entries` command removing orphaned boot entries with optional `--gc` pass
  - `system packages add/remove/list/export/import` commands for imperative system package management
  - System packages managed via `~/.config/ekapkgs/system-packages.toml` manifest
  - Immediate install/remove via dedicated nix profile at `/nix/var/nix/profiles/ekapkgs-system-packages`
  - Export/import manifest for syncing system packages across machines
- `home switch/build/generations/packages` commands replacing home-manager
  - `home packages add/remove/list/export/import` commands for imperative package management
  - Packages managed via `~/.config/ekapkgs/home-packages.toml` manifest
  - Immediate install/remove via dedicated nix profile at `~/.ekapkgs-packages`
  - Export/import manifest for syncing packages across machines
- `env` command for directory-scoped package environments (direnv-style)
  - `env init/add/remove/list/reload/allow/disallow/hook` for manifest and trust management
  - `env flake-add/flake-remove/flake-pin` for composable multi-flake dev shells
  - Per-directory `.ekapkgs-env.toml` manifest with `[[packages]]` and `[[flakes]]` sections
  - Multiple flake dev shells composable into a single environment with input overrides
  - `flake-pin` locks flake entries to specific revisions (auto-resolves if omitted)
  - Shell hooks for bash, zsh, and fish that auto-activate/deactivate on `cd`
  - File watching: hooks detect changes to `flake.nix`, `flake.lock`, and the manifest, then auto-reload
  - Trust model: `env allow` / `env disallow` gate auto-activation (re-allow required after manifest edits)
  - Profiles cached at `~/.cache/ekapkgs/envs/<hash>/profile`
- `deploy` command with build, transfer, and activation lifecycle
- `develop` command with cache-aware pre-fetching for dev environments
- `flake show/metadata/update-diff` commands for flake introspection
  - `flake update-diff` shows closure size comparison before committing input updates
- `closure size/why-depends/diff` commands for closure analysis
- `log` command for viewing build logs
- `dry-run` command for build plan analysis with cache breakdown
- `store gc/optimize/verify` commands for nix store management
- `doctor` command checking nix, store, caches, and disk space
- `cache warm` command computing closure diffs between flake.lock versions for CI/CD pre-warming
- `cache push --sources-only` for low-bandwidth links transferring derivation graphs and FODs instead of built NARs
- `cache add/remove/list` commands for managing named caches (cachix-style)
  - `cache push mycache /nix/store/...` — push using cache name as positional arg
  - `cache auth login/token` now operate on cache names, not URLs
- `cache auth token` command to mint push tokens via HTTP (`POST /api/v1/tokens`)
- `cache add` auto-discovers the server's public signing key via `GET /api/v1/cache-info`
- `EKAPKGS_TOKEN` environment variable for push authentication (useful in nix post-build hooks)
- `fuse mount/unmount/status` commands for on-demand `/usr/lib` FUSE layer
  - Mounts a read-only FUSE filesystem serving shared libraries from a Nix binary cache
  - Soname index (`sonames.json.zst`) maps library names to Nix packages with `meta.priority` conflict resolution
  - On-demand download via existing 3-tier negotiate flow (CAS chunks → gRPC streaming → HTTP batch)
  - Per-store-hash download deduplication for concurrent library loads from the same package
  - Designed for use with nix-ld; transitive deps use per-DSO resolution caches and bypass `/usr/lib`
  - Requires root for system-wide mount with `allow_other`
  - Index behind `Arc<RwLock>` for future SIGHUP-based live reload
- `substituter` local proxy implementing nix binary cache protocol with batched narinfo queries
  - Critical path prioritization downloading target binary and runtime deps first for faster time-to-first-run
- Build progress monitor with live DAG display
- Resumable downloads with HTTP Range request support

- `build` and `run` fetch through the same CAS chunk → gRPC stream → HTTP cascade as `cache pull`; they only used HTTP. Each tier passes the paths it could not import to the next
  - Checking which closure paths are already local takes one `nix path-info --json` call instead of one per path whenever any path was missing
  - The FUSE layer checks the local store before downloading a library's closure, so dependencies already present are no longer fetched again
- Delta downloads work: the client dumped `/nix/store/<hash>` (a bare hash, never a valid path) as the delta base, so every delta failed, and on the gRPC stream tier the path was then silently skipped instead of falling back to HTTP
- The local chunk cache is trimmed back to 8 GiB once it passes 10 GiB, freeing chunks no kept path uses; eviction almost never freed anything. Chunk files are written atomically, so an interrupted write can't leave a truncated chunk behind
- `substituter` reuses one gRPC connection, caches misses for the same TTL as hits, and streams NARs instead of buffering them twice
- `cache push` queries path info once for the whole closure instead of 2–4 `nix path-info` calls per path; `--sources-only` evaluates the derivation graph once
- `home services` units made from a `command` have one directive per line; `ExecStart` swallowed `Restart=on-failure` as an argument and `[Install]` lost `WantedBy=default.target`
- `status services` reads env services from the project's process-compose file, as `env services status` does
- `deploy --build-host` no longer downloads the closure into the local store first, and `deploy --dry-run` no longer builds or downloads anything
- Without `$HOME`-based XDG directories, the config directory falls back to `$HOME/.config/ekapkgs` instead of a relative directory literally named `~`
- The bash and fish env hooks walk up to the project root without forking `pwd`/`dirname` on every prompt
- `closure sbom` walks the closure with `builtins.genericClosure`, which is linear and no longer hits Nix's call-depth limit on large closures (metadata was silently dropped); `sbom diff` evaluates both sides in parallel
- The build progress display redraws at most every 100 ms instead of on every nix log line

### Server

- `compress-chunks` replaces chunk files; it deleted each recompressed temp file before the rename, so no file changed while the database recorded the new size and level
- `max_ldm_encoders` limits concurrent long-distance-matching encoders; the permit was released as soon as it was taken
- The negotiate download plan ignores self-references, so self-referencing paths and everything depending on them are no longer all pushed into the last batch
- Paths pushed to the filesystem backend after startup are registered for garbage collection
- Chunk reads, negotiation (closure expansion, signing, delta selection, plan building), narinfo lookups and history writes run on the blocking pool instead of stalling async workers; NAR downloads no longer start a blocking task per 64 KiB
- The directory listing page no longer shows a stray backslash and `n` before the table header
- The unbuildable `s3` feature and its AWS dependencies are removed; `type = "s3"` gives a clear error
- The castore checks a NAR against its narinfo's `NarHash` and `NarSize`, whichever is uploaded first, and rejects the upload on a mismatch; mismatched narinfos used to be kept and served
- Logs go to stderr, and `-v`/`-q` set the log level
- A workspace build (`cargo build --workspace`) no longer panics when TLS is configured; it chooses rustls' aws-lc-rs provider explicitly instead of failing because the client also brings in ring
- Much lower server memory use (measured with 8 NARs, 7.8 GB, uploaded 4 at a time: peak RSS 10.4 GiB → 84 MiB, idle 3.0 GiB → 60 MiB)
  - NAR uploads are streamed into the castore: files are chunked and stored as they arrive and only row metadata is kept until one short commit, instead of holding the whole NAR twice. The write lock is held only for that commit
  - Uses jemalloc with background purge threads; glibc malloc never returned freed upload buffers to the kernel
  - SQLite reader page caches are 16 MiB instead of 128 MiB, and readers unused for 5 minutes are closed
  - At most 16 tokio worker threads by default instead of one per core (`TOKIO_WORKER_THREADS` overrides)
  - Range requests for uncompressed NARs are streamed instead of loading the whole NAR
  - Delta computations share one server-wide limit, `NegotiateChunks` requests are limited to 8 at a time, and `max_ldm_encoders` defaults to 4
  - Uploaded NARs with invalid entry names (empty, `.`, `..`, containing `/` or NUL) are rejected
- `cache status` memory report is accurate
  - Shows jemalloc's live heap, page and metadata bytes
  - The mmapped database is counted once instead of once per connection (it showed 7.2 GiB for at most 1 GiB of pages)
  - Without allocator stats, shows how much anonymous memory the listed components don't explain
- Threshold signing requiring k-of-n independent certificate signatures
- Prometheus metrics endpoint for server observability
- Delta transfers using zstd dictionary compression between NAR versions
- gRPC NAR streaming for single-connection closure transfer
- Content-addressed storage backend with chunk-level deduplication
- `POST /api/v1/tokens` endpoint for minting push tokens via HTTP (gated by `EKAPKGS_ADMIN_TOKEN`)
  - Compatible with systemd EnvironmentFile, sops-nix, and agenix
  - Tokens persisted to `tokens.json` and immediately usable
- `GET /api/v1/cache-info` endpoint returning public signing key
- Dynamic write token management via `Arc<RwLock>` (no server restart needed)
- Token store defaults to XDG data directory (`~/.local/share/ekapkgs-serve/tokens.json`)
- Path traversal prevention and constant-time token comparison
  - Request body size limits and narinfo validation on push
  - Delta cache capped at 256 MiB to prevent unbounded memory growth

### Infrastructure

- Relicensed from MPL-2.0 to `MIT OR Apache-2.0`; every crate now declares the workspace licence, and `LICENSE-MIT` and `LICENSE-APACHE` are included
- The iets package declares `pkg-config` and `zstd`, so it builds against nixos-unstable, whose cargo setup hook makes `zstd-sys` link the system zstd

## 0.1.0

### Client

- `build/run/shell` commands wrapping nix with negotiated substitution
- `cache push/pull` commands for uploading and pre-fetching closures
  - `cache auth login/logout/status` commands for cache credential management
- Protobuf negotiation protocol resolving entire closures in a single gRPC round trip
- Certificate-based signing with CA keypair management for key rotation without client changes

### Server

- Binary cache server with nix-store and filesystem storage backends
  - LRU garbage collection for bounded filesystem cache
  - Server-side token management for push authentication
- Standard nix binary cache compatibility on the same port as gRPC

### Infrastructure

- CI pipeline with check, clippy, format, test, and nix build jobs
- Nix flake packaging and dev shell
