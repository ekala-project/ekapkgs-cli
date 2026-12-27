# ekapkgs-cli

A unified Nix CLI that replaces several standalone tools with a single
binary. Two binaries: `ekapkgs` (client) and `ekapkgs-serve` (server).

`ekapkgs` combines the functionality of:

- **nix** — build, run, shell, develop, flake operations with integrated caching
- **nixos-rebuild** — `ekapkgs system` for system configuration management with auto-rollback
- **home-manager** — `ekapkgs home` for per-user dotfiles, packages, and services
- **nix-index** — `ekapkgs search` for packages, options, and file search with cached indexes
- **nix-prefetch / nix-init** — `ekapkgs template` for generating Nix expressions with GitHub metadata fetching
- **nix copy / cachix** — `ekapkgs cache` with a negotiated binary cache protocol (single round trip)
- **nix-env / devenv** — `ekapkgs env` for per-directory dev environments with shell hook activation
- **nix registry** — `ekapkgs registry` for flake registry management
- **syft / trivy** — `ekapkgs closure sbom` for CycloneDX SBOM generation from Nix closures
- **nix-ld + FHS** — `ekapkgs fuse` for on-demand `/usr/lib` shared library serving via FUSE

## Why

The standard nix binary cache protocol requires ~3N HTTP requests for an
N-path closure (HEAD + GET narinfo + GET NAR, per path). `ekapkgs` sends
the full set of needed hashes to the server in one gRPC call and gets back
a manifest of everything available, with a topologically-sorted download plan.

The server also supports certificate-based signing (key rotation without
client config changes) and serves as a drop-in nix binary cache for
backward compatibility.

## Client

### Build, run, shell

```
ekapkgs build nixpkgs#hello
ekapkgs run nixpkgs#hello
ekapkgs shell nixpkgs#hello nixpkgs#jq
ekapkgs develop                         # cache-aware nix develop
ekapkgs develop .#devShells.x86_64-linux.default
```

### Try a package without installing it

```
ekapkgs try cowsay -- cowsay hello         # run one command with the package
ekapkgs try jq ripgrep                     # interactive shell with both
ekapkgs try my-tool --flake github:user/repo -- my-tool --help
ekapkgs wtf htop                           # find a package providing `htop` and run it
ekapkgs wtf cowsay hello                   # arguments go to the command
```

`try` wraps `nix shell` and leaves nothing in your profile. `wtf` searches
nixpkgs (or `--flake`) for packages that provide the command, asks you to
pick one when there are several, and runs it.

### Cache management

```
ekapkgs cache add mycache http://localhost:8080    # register a named cache
ekapkgs cache list                                 # show configured caches
ekapkgs cache remove mycache                       # remove a cache entry

ekapkgs cache push --cache mycache nixpkgs#hello   # push a closure
ekapkgs cache push --sources-only nixpkgs#hello    # push sources and .drv graph only
ekapkgs cache pull --cache mycache nixpkgs#firefox # pre-fetch a closure

ekapkgs cache warm .#nixosConfigurations.prod --from-flake-lock-diff HEAD~1..HEAD
ekapkgs cache warm .#nixosConfigurations.prod --old old.lock --new flake.lock

ekapkgs cache status                               # storage, dedup, GC limits/rotation, memory
ekapkgs cache history -o history.csv               # past status snapshots as CSV

ekapkgs cache auth login mycache --token TOKEN     # save push credentials
ekapkgs cache auth logout mycache                  # forget them
ekapkgs cache auth token mycache --admin-token SECRET  # mint token from server
ekapkgs cache auth status                          # show caches and auth status
```

`push`, `pull`, `status` and `history` take a cache name or URL with
`--cache`. Without it they use `EKAPKGS_CACHE_URL` if set, then the primary
cache from `config.toml`. The `EKAPKGS_TOKEN` environment variable can be
used for push authentication, which is useful in nix post-build hooks with
a credentials file.

`push --sources-only` sends only the sources and the derivation graph, for
slow links: the receiving machine builds from source instead of
downloading built NARs. `warm` evaluates the installable against an old and
a new `flake.lock` (from a git range, or two files) and downloads the
paths that changed, so a later switch or deploy finds them locally.

#### Local substituter proxy

```
ekapkgs substituter                        # listen on localhost:7422
ekapkgs substituter --port 8000 --upstream https://cache.example.org
```

Runs a local HTTP binary cache that batches Nix's narinfo queries into
negotiate calls to the upstream ekapkgs server (default: the primary
cache). Point Nix at it with `substituters = http://localhost:7422` to get
the single-round-trip protocol from plain `nix` commands.

### Closure analysis

```
ekapkgs closure size nixpkgs#hello          # size breakdown by path
ekapkgs closure why-depends nixpkgs#hello nixpkgs#glibc
ekapkgs closure diff nixpkgs#hello nixpkgs#curl
ekapkgs closure diff /nix/store/…-a.drv /nix/store/…-b.drv  # why two builds differ
ekapkgs closure diff A.drv B.drv --depth 3                  # limit recursion
ekapkgs closure sbom nixpkgs#hello          # CycloneDX 1.7 SBOM (runtime closure)
ekapkgs closure sbom nixpkgs#hello --buildtime        # include build-time deps
ekapkgs closure sbom nixpkgs#hello --format csv       # CSV output
ekapkgs closure sbom nixpkgs#hello -o sbom.cdx.json   # write to file
ekapkgs closure sbom-diff OLD NEW                      # diff two closures by package
ekapkgs closure sbom-diff OLD NEW --format json        # structured JSON diff
ekapkgs closure sbom-diff OLD NEW --format csv         # CSV diff
ekapkgs closure docker nixpkgs#hello                   # build and `docker load` an image
ekapkgs closure docker nixpkgs#hello --name hello --tag 1.0 -o hello.tar
ekapkgs closure docker nixpkgs#redis --entrypoint redis-server --cmd /etc/redis.conf
```

`closure diff` on two `.drv` paths diffs the derivations recursively, like
`nix-diff`, to show why the builds differ. For anything else it runs
`nix store diff-closures`.

`closure docker` builds a layered image of the runtime closure with
`dockerTools.streamLayeredImage`. The entrypoint defaults to
`meta.mainProgram` when the package sets it.

Package metadata (CPE, PURL, license, description, source URLs, position)
is extracted via `nix eval --apply` with recursive dependency traversal,
enriching the full closure. Multi-output packages are coalesced into single
components. Each component includes `nix:output_path` and `nix:position`
properties, source distribution external references, and is typed as
`application` when `meta.mainProgram` is defined. For ekaos system closures,
additional metadata (role, provenance) comes from the embedded package
manifest.

`sbom-diff` compares closures by package name and reports version changes,
added/removed packages, and metadata changes including new or resolved CVEs,
license changes, and source provenance shifts. Each entry includes a PURL
identifier (when available) for downstream tooling correlation.

### Build log and dry run

```
ekapkgs log nixpkgs#hello                  # show build log
ekapkgs dry-run nixpkgs#hello              # build plan with cache breakdown
```

### Store management

```
ekapkgs store gc                           # garbage collect
ekapkgs store gc --older-than 30d          # delete paths older than 30 days
ekapkgs store gc --dry-run                 # preview what would be deleted
ekapkgs store optimize                     # deduplicate via hardlinks
ekapkgs store verify --all                 # check store integrity
ekapkgs store verify --all --repair        # repair invalid paths
```

### Flake introspection

```
ekapkgs flake show                         # colored output tree
ekapkgs flake metadata                     # input dependency tree with revisions
ekapkgs flake update-diff nixpkgs          # show closure diff before committing update
```

### Flake registry

Manage flake registries (symbolic identifiers like `nixpkgs` that map to
full flake URLs):

```
ekapkgs registry list                      # show all registry entries
ekapkgs registry add nixpkgs github:NixOS/nixpkgs  # add/replace entry
ekapkgs registry remove nixpkgs            # remove entry
ekapkgs registry pin nixpkgs               # pin to current revision
ekapkgs registry unpin nixpkgs             # remove pin (restore floating)
ekapkgs registry resolve nixpkgs           # show resolved URL
```

### System management

Replaces `nixos-rebuild` for local system configuration:

```
sudo ekapkgs system switch                 # build and activate
sudo ekapkgs system switch --dry-run       # show what activating would change
sudo ekapkgs system boot                   # add boot entry, activate on reboot
sudo ekapkgs system test                   # activate, leaving profile and boot entry
ekapkgs system build                       # build only, print store path
ekapkgs system list-generations            # list system generations
ekapkgs system diff                        # closure diff against /run/current-system
ekapkgs system update-check                # are updates available? (--json)
sudo ekapkgs system update                 # nix flake update, then rebuild
sudo ekapkgs system rollback               # roll back to previous generation
sudo ekapkgs system rollback 42            # roll back to generation 42
ekapkgs system rollback --dry-run          # preview rollback
ekapkgs system prune-boot-entries          # remove orphaned boot entries from ESP
ekapkgs system prune-boot-entries --gc     # garbage collect first, then prune
ekapkgs system prune-boot-entries --dry-run
```

`system diff` and `update-check` exit 0 when there is something to update
and 1 when the system is up to date, so scripts can test them.

`switch`, `boot`, `test`, `rollback` and `update` need root. ekaos
configurations are switched in-process: units are stopped, started,
restarted and reloaded the way NixOS's switch-to-configuration does it,
one switch at a time, and a dropped SSH session does not interrupt it.
Other configurations, e.g. NixOS, run their own `switch-to-configuration`.

If activation fails, the previous profile is restored and the previous
system is re-activated (`boot` reinstalls its boot entry instead).

#### Imperative system packages

Add packages to the system imperatively. Managed via
`~/.config/ekapkgs/system-packages.toml` with immediate install (via sudo)
into a dedicated nix profile at `/nix/var/nix/profiles/ekapkgs-system-packages`:

```
ekapkgs system packages add htop vim         # add and install (requires sudo)
ekapkgs system packages remove htop          # remove from manifest and profile
ekapkgs system packages list                 # list installed packages
ekapkgs system packages present htop         # exit 0 if all are installed
ekapkgs system packages missing htop         # exit 0 if none are installed
ekapkgs system packages export -o sys.toml   # export manifest
ekapkgs system packages import sys.toml      # import and install
```

### Home configuration

Replaces `home-manager` for per-user dotfiles, packages, and environment:

```
ekapkgs home switch                        # build and activate home config
ekapkgs home build                         # build only, print store path
ekapkgs home update                        # nix flake update, then rebuild
ekapkgs home generations                   # list home generations
ekapkgs home rollback                      # roll back to previous generation
```

If activation fails during `home switch`, the previous generation is
automatically re-activated.

Home configuration is defined in the ekaos module system under
`users.users.<name>` and built via `system.build.home`.

#### Imperative home packages

Add packages to your home without editing nix configuration. Managed via
`~/.config/ekapkgs/home-packages.toml` with immediate install into a
dedicated nix profile at `~/.ekapkgs-packages`:

```
ekapkgs home packages add alacritty ripgrep  # add and install immediately
ekapkgs home packages remove alacritty       # remove from manifest and profile
ekapkgs home packages list                   # list installed packages
ekapkgs home packages list --json            # machine-readable output
ekapkgs home packages present rg jq          # exit 0 if all are installed or on PATH
ekapkgs home packages missing rg             # exit 0 if none are
ekapkgs home packages export                 # print manifest to stdout
ekapkgs home packages export -o pkgs.toml    # export to file
ekapkgs home packages import pkgs.toml       # import and install
ekapkgs home packages import pkgs.toml --merge  # merge with existing
```

Packages can come from different flakes:

```
ekapkgs home packages add my-tool --flake github:user/repo
```

#### Home services

Run user services (systemd user units) without writing Nix. Managed via
`~/.config/ekapkgs/home-services.toml`:

```
ekapkgs home services add redis --template redis       # add from a template and start it
ekapkgs home services add my-api --flake . --set ports.http.port=8080
ekapkgs home services set my-api ports.http.port 9090  # change an option
ekapkgs home services unset my-api ports.http.port     # back to the default
ekapkgs home services disable redis                    # keep the config, stop running it
ekapkgs home services enable redis
ekapkgs home services apply --dry-run                  # preview changes to the units
ekapkgs home services apply                            # build and sync with systemd
ekapkgs home services status                           # runtime status (--json)
ekapkgs home services logs redis -f                    # follow logs (-n, --since)
ekapkgs home services restart redis
ekapkgs home services list --all                       # include disabled services
ekapkgs home services inspect redis                    # fully resolved configuration
ekapkgs home services schema redis                     # available options
ekapkgs home services validate                         # check the manifest
ekapkgs home services update                           # rebuild packages and restart
ekapkgs home services remove redis --purge             # also delete its data
ekapkgs home services export -o services.toml
ekapkgs home services import services.toml --merge
ekapkgs home services linger --enable                  # keep services running after logout
```

Templates: `redis`, `postgres`, `mysql`, `mongodb`, `rabbitmq`, `nats`,
`minio`, `nginx`, `caddy`, `memcached`, `clickhouse`. `add` and `remove`
apply the change right away; pass `--no-apply` to only edit the manifest.

### Directory environments

Per-directory package environments with automatic activation. Each
directory can have a `.ekapkgs-env.toml` manifest specifying packages
and flake dev shells.

When flake dev shells are configured, the shell hook spawns a child shell
with the full dev environment (environment variables, compiler flags,
pkg-config paths, etc.) pre-loaded from a cached `nix print-dev-env`
render. Entering the directory pushes the child shell; leaving it pops
back to the parent. The environment is pre-rendered on first use and
re-rendered automatically when manifest or flake files change.

For packages-only manifests (no `[[flakes]]`), the hook uses lightweight
PATH-only activation without spawning a child shell.

```
ekapkgs env init                           # create .ekapkgs-env.toml
ekapkgs env add jq ripgrep fd              # add packages
ekapkgs env remove fd                      # remove a package
ekapkgs env list                           # show packages and flakes
ekapkgs env status                         # active? trusted? (--json)
ekapkgs env reload                         # rebuild profile from manifest
ekapkgs env clean                          # delete cached profiles and renders
ekapkgs env allow                          # trust this environment
ekapkgs env disallow                       # revoke trust
```

#### Composable flake dev shells

Multiple flakes can be composed into a single environment. Each can
specify a dev shell attribute, pinned revision, and input overrides:

```
ekapkgs env flake-add .                    # add local flake
ekapkgs env flake-add github:user/repo --devshell python
ekapkgs env flake-add github:other/tools --rev abc123
ekapkgs env flake-add github:foo/bar --override-input nixpkgs=github:NixOS/nixpkgs/nixos-24.05
ekapkgs env flake-remove github:user/repo
ekapkgs env flake-pin github:other/tools   # pin to current revision
ekapkgs env flake-pin github:other/tools --rev deadbeef
```

#### Dev shell services

Services scoped to a directory environment run under
[process-compose](https://github.com/F1bonacc1/process-compose) while you
work in it:

```
ekapkgs env services add redis --template redis
ekapkgs env services add worker --set command=./run-worker.sh
ekapkgs env services list                  # (--json)
ekapkgs env services status
ekapkgs env services restart worker
ekapkgs env services remove worker
```

#### Shell hooks

Add to your shell configuration for automatic activation on `cd`:

```bash
# ~/.bashrc
eval "$(ekapkgs env hook bash)"

# ~/.zshrc
eval "$(ekapkgs env hook zsh)"

# ~/.config/fish/config.fish
ekapkgs env hook fish | source
```

The hook automatically activates when you enter a directory with a trusted
`.ekapkgs-env.toml`, deactivates when you leave, and reloads when
`flake.nix`, `flake.lock`, or the manifest changes.

#### Manifest format

```toml
version = 1
flake = "nixpkgs"

[[packages]]
name = "jq"

[[packages]]
name = "my-tool"
flake = "github:user/repo"

[[flakes]]
ref_ = "."
devshell = "default"

[[flakes]]
ref_ = "github:other/tools"
devshell = "default"
rev = "abc123def456"

[flakes.inputs]
nixpkgs = "github:NixOS/nixpkgs/nixos-24.05"
```

### Package templates

Generate core-pkgs-compatible Nix package expressions from templates.
Supports auto-detection from source files and GitHub/GitLab URL metadata
fetching with source hash prefetching.

```
ekapkgs template rust --stdout                 # print Rust template to stdout
ekapkgs template python default.nix            # write Python template to file
ekapkgs template auto                          # auto-detect from source files
ekapkgs template go --from-url github.com/user/repo   # fetch metadata from GitHub
ekapkgs template cmake --pname mylib --version 1.0.0  # override metadata
ekapkgs template meson --license lgpl21Plus            # set license
ekapkgs template auto --from-url gitlab.com/group/project
ekapkgs template rust --from-url git.example.org/user/repo --forge gitlab  # self-hosted
```

Available templates: `stdenv`, `cmake`, `meson`, `rust`, `go`, `python`, `auto`.

Generated expressions use core-pkgs conventions: `finalAttrs` pattern,
`tag` instead of `rev` in fetchers, `cmakeEntries`/`mesonEntries` for
structured build options, `pyproject = true` with `build-system` for
Python, and no `maintainers` in meta.

### Search

Search packages, configuration options, or files. Indexes are cached
locally as ZSTD-compressed JSON and auto-generated on first use.

```
ekapkgs search packages hello              # search by name/description
ekapkgs search packages hello --json       # machine-readable output
ekapkgs search options boot.loader         # search configuration options
ekapkgs search files bin/hello             # find which package provides a file
ekapkgs search update                      # regenerate indexes
ekapkgs search update --remote https://...  # download pre-built indexes
```

### On-demand shared libraries (FUSE)

Mount a FUSE filesystem at `/usr/lib` to serve shared libraries on-demand
from a Nix binary cache. Designed for use with nix-ld so unpatched binaries
with `/usr/lib` on their RPATH can transparently load Nix-provided `.so`
files without pre-installing packages.

When a process opens a library (e.g. `libxml2.so.2`), the FUSE layer
resolves the soname to a Nix package via a CI-generated index, downloads
the package if needed, and serves the file from `/nix/store`.

```
sudo ekapkgs fuse mount                    # mount at /usr/lib (requires root)
sudo ekapkgs fuse mount --foreground       # stay in foreground (for systemd)
sudo ekapkgs fuse mount --mountpoint /opt/lib  # custom mount point
ekapkgs fuse status                        # check if mounted
sudo ekapkgs fuse unmount                  # unmount
```

Requires a soname index (`sonames.json.zst`) available via `index_url` in
the client config. Transitive dependencies of Nix-built libraries use
per-DSO resolution caches and do not hit `/usr/lib`.

### Remote deployment

```
ekapkgs deploy .#nixosConfigurations.prod --target-host prod-server
ekapkgs deploy .#nixosConfigurations.prod --target-host prod-server --mode boot
ekapkgs deploy .#nixosConfigurations.prod --target-host prod-server --build-host builder
ekapkgs deploy .#nixosConfigurations.prod --target-host prod-server --dry-run
```

If remote activation fails, `deploy` prints the SSH command to roll back
the target host to its previous configuration.

### Build leases

Lend a machine's Nix builder to someone else for a fixed time, or build on a
machine someone lent you. Neither side needs SSH access, open ports or a
shared account. The lender prints a ticket, the borrower redeems it, and the
two machines connect over [iroh](https://www.iroh.computer/): directly when
they can, and through a relay server when they can't.

On the machine lending its builder:

```
ekapkgs lease grant                        # lend for 1 hour (the default)
ekapkgs lease grant --ttl 4h --jobs 8      # lend for 4 hours, 8 builds at once
```

`grant` prints a ticket starting with `ekalease1` and keeps running until
the lease expires or you press Ctrl-C. Send the ticket to the borrower
privately: whoever has it can redeem the lease.

On the borrowing machine, run a command with the lease as Nix's builder:

```
ekapkgs lease connect -- nix build .#foo   # prompts for the ticket
ekapkgs lease connect - -- nix build .#foo --max-jobs 0 < ticket.txt
```

`connect` sets `builders` (and `builders-use-substitutes`) for the command
through `NIX_CONFIG`, and closes the connection when the command exits,
passing on its exit status. Nix still builds locally when the lease has no
free slot or can't build a derivation. Add `--max-jobs 0` to send every
build to the lender. Reading the ticket from stdin (omit it, or pass `-`)
keeps it out of the process list and shell history.

Without a command, `connect` prints a `--builders` argument to pass to Nix
yourself and keeps the lease open until Ctrl-C or until it expires:

```
$ ekapkgs lease connect
Paste the lease ticket and press Enter:
...
--builders 'unix:///run/user/1000/ekapkgs/lease-1a2b3c4d5e.sock x86_64-linux - 8 1 big-parallel,kvm -'
```

Then, from another terminal: `nix build .#foo --builders '...'`.

#### What each side needs

- **Lender:** a Nix that supports `nix daemon --stdio --force-untrusted
  --process-ops`. `lease grant` checks this before printing a ticket and
  stops with an error if the local Nix can't. The experimental features it
  needs are turned on for that command only.
- **Borrower:** be in `trusted-users` on your own machine. The Nix daemon
  ignores `builders` from users it doesn't trust, and `lease connect` warns
  if you aren't trusted.

#### What the borrower can do on the lender

The borrower's builds run on the lender as an untrusted Nix client, the same
as builds from any unprivileged local user. They run in the Nix sandbox, and
the lender refuses unsigned input-addressed paths from the borrower. Until the lease
ends, the borrower can also read any path in the lender's Nix store. Don't
lend a machine whose store holds secrets.

#### How a lease ends

- At the time set by `--ttl`. The lender cuts off any build still running,
  and a command run by `connect` fails with "the lease expired".
- When the lender presses Ctrl-C.
- For the borrower, when `connect` exits. A ticket can be redeemed only
  once, by one `connect` run. That run may reconnect after a network change,
  but running `connect` again with the same ticket is refused, so ask the
  lender for a new one.

#### Options

| `lease grant` | Default | |
|---|---|---|
| `--ttl` | `1h` | How long the lease lasts: `90s`, `30m`, `2h`, `1d` (a bare number means minutes) |
| `--jobs`, `-j` | this machine's `max-jobs` | Builds the borrower may run at once |
| `--systems` | `system` and `extra-platforms` | System types to offer, comma-separated |
| `--features` | `system-features` | System features to offer, comma-separated |
| `--relay URL` | the public n0 relays | Use this relay server instead, e.g. a self-hosted `iroh-relay`. Repeat for more than one |
| `--no-relay` | | Don't use relays. The borrower must reach this machine directly (same LAN, VPN or a forwarded port) |

| `lease connect` | Default | |
|---|---|---|
| `TICKET` | read from stdin | The ticket from `lease grant`, or `-` for stdin |
| `--socket PATH` | `$XDG_RUNTIME_DIR/ekapkgs/lease-<lender>.sock` | Unix socket Nix connects to for the lease |
| `--relay URL` | the relays in the ticket | Use this relay server instead. Repeat for more than one |
| `--no-relay` | | Don't use relays; connect to the lender's direct addresses only |

The ticket carries the lender's relays, so a borrower normally needs no relay
options.

### System diagnostics

```
ekapkgs doctor                             # check nix, store, caches, disk space
ekapkgs status services                    # home and dev shell services in one list (--json)
```

### Shell completions

```
ekapkgs completions bash > ~/.bash_completion.d/ekapkgs
ekapkgs completions zsh > ~/.zsh/completions/_ekapkgs
ekapkgs completions fish > ~/.config/fish/completions/ekapkgs.fish
```

### Configuration

Config at `~/.config/ekapkgs/config.toml`:

```toml
[[caches]]
name = "mycache"
url = "https://cache.ekapkgs.org"
token = "ekap_..."
priority = 10
```

## Server

```
# Quick start — serve from local nix store
ekapkgs-serve --signing-key cache-key.sec --storage nix-store

# With config file
ekapkgs-serve --config /etc/ekapkgs-serve/config.toml

# Token management (offline — requires server restart)
ekapkgs-serve token create ci-main
ekapkgs-serve token create ci-pr --read-only
ekapkgs-serve token list
ekapkgs-serve token revoke ci-main

# Dynamic token minting (on a running server, no restart)
# Set EKAPKGS_ADMIN_TOKEN via env var or systemd EnvironmentFile
EKAPKGS_ADMIN_TOKEN=secret ekapkgs-serve --signing-key key --storage /tmp/cache
ekapkgs cache auth token mycache --admin-token secret

# Certificate signing (optional)
ekapkgs-serve generate-ca ekapkgs-root-ca-1
ekapkgs-serve issue-cert cache-2025 --ca-key ekapkgs-root-ca-1.sec --ca-name ekapkgs-root-ca-1

# Recompress castore chunks to the current zstd level (offline)
ekapkgs-serve compress-chunks /var/cache/ekapkgs --dry-run
ekapkgs-serve compress-chunks /var/cache/ekapkgs -j 8
```

Server config:

```toml
[server]
bind = "0.0.0.0:8080"

[storage]
backend = "filesystem"  # or "nix-store" or "castore"
path = "/var/cache/ekapkgs"

[storage.gc]
max_size = "50GiB"
gc_interval_secs = 300

[signing]
secret_key_file = "/etc/ekapkgs-serve/cache-key.sec"

[signing.certificate]
cert_file = "/etc/ekapkgs-serve/cache-2025.cert.json"
private_key_file = "/etc/ekapkgs-serve/cache-2025.key"

[auth]
write_tokens = ["legacy-token-if-needed"]
```

### Storage backends

- **filesystem** — reads/writes a cache directory (`{hash}.narinfo` + `nar/`).
  Supports LRU garbage collection with configurable size limits.
- **nix-store** — serves directly from `/nix/store` via the nix daemon,
  like `nix-serve`. No cache directory needed.
- **castore** — content-addressed storage with chunk-level deduplication.
  Decomposes NARs into a blake3 Merkle tree of FastCDC chunks. Identical
  file content across store paths is stored once. Clients negotiate at
  the chunk level and download only data they don't already have locally.
  Supports LRU garbage collection. Typical storage savings: 30-50%.

### Nix compatibility

The server speaks the standard nix binary cache protocol on the same port
as gRPC. Plain `nix build --substituters http://your-server` works unchanged.

## Building

Requires Rust 1.91+, `protoc`, and `libfuse3-dev`:

```
nix shell nixpkgs#gcc nixpkgs#protobuf nixpkgs#fuse3
cargo build --workspace
cargo test --workspace
```

## Project structure

```
crates/
  ekapkgs/                   # client binary
  ekapkgs-serve/             # server binary
  ekapkgs-protocol/          # protobuf types + cert verification (no IO)
  ekapkgs-nix/               # nix CLI wrapping
  ekapkgs-ui/                # logging, progress bars
  ekaos-switch/              # in-process switch engine for ekaos systems
  ekapkgs-integration-tests/ # end-to-end tests against a real server
proto/
  ekapkgs/v1/                # canonical .proto definitions
nix/                         # packaging, dev shell, NixOS module, VM tests
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
