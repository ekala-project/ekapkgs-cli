use std::path::PathBuf;

use clap::{Parser, Subcommand};
#[allow(unused_imports)]
use clap_complete::engine::ArgValueCompleter;

#[allow(unused_imports)]
use crate::completions as compl;

#[derive(Parser)]
#[command(
    name = "ekapkgs",
    about = "Nix CLI wrapper with negotiated binary cache"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    #[command(flatten)]
    pub verbose: clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Build a nix package.
    Build {
        /// The installable to build (e.g., `nixpkgs#hello`; default: `.`,
        /// as for `nix build`).
        #[arg(default_value = ".")]
        installable: String,

        /// Extra arguments passed through to nix.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Run a nix package.
    Run {
        /// The installable to run (e.g., `nixpkgs#hello`; default: `.`, as
        /// for `nix run`).
        #[arg(default_value = ".")]
        installable: String,

        /// Extra arguments passed through to nix / the program.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Enter a shell with the given packages available.
    Shell {
        /// The installable(s) to make available.
        #[arg(required = true)]
        installable: Vec<String>,

        /// Extra arguments passed through to nix (after `--`).
        #[arg(last = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Enter a development environment with cache pre-fetching.
    Develop {
        /// The flake reference for the dev shell (default: `.`).
        #[arg(default_value = ".")]
        installable: String,

        /// Extra arguments passed through to nix develop.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Manage binary caches.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },

    /// Analyze nix closures.
    Closure {
        #[command(subcommand)]
        command: ClosureCommand,
    },

    /// Deploy a NixOS configuration to a remote host.
    Deploy {
        /// The NixOS configuration installable (e.g., `.#nixosConfigurations.prod`).
        installable: String,

        /// Target host to deploy to (SSH destination).
        #[arg(long)]
        target_host: String,

        /// Host to build on (default: local machine).
        #[arg(long)]
        build_host: Option<String>,

        /// Activation mode.
        #[arg(long, value_enum, default_value = "switch")]
        mode: ActivationMode,

        /// Only show what would be done.
        #[arg(long)]
        dry_run: bool,
    },

    /// Lend this machine's Nix builder, or build on a lent one, for a while.
    Lease {
        #[command(subcommand)]
        command: LeaseCommand,
    },

    /// Flake introspection and management.
    Flake {
        #[command(subcommand)]
        command: FlakeCommand,
    },

    /// Manage flake registries.
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
    },

    /// Manage the local nix store.
    Store {
        #[command(subcommand)]
        command: StoreCommand,
    },

    /// Show build log for a derivation.
    Log {
        /// The installable to show logs for.
        installable: String,
    },

    /// Show what will be built vs substituted (dry run).
    DryRun {
        /// The installable to analyze.
        installable: String,

        /// Extra arguments passed through to nix.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Manage per-user home configurations.
    Home {
        #[command(subcommand)]
        command: HomeCommand,
    },

    /// Manage the local system configuration (nixos-rebuild replacement).
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },

    /// Search packages, options, or files.
    Search {
        #[command(subcommand)]
        command: SearchCommand,
    },

    /// Manage directory-scoped package environments.
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },

    /// Show status across all scopes.
    Status {
        #[command(subcommand)]
        command: StatusCommand,
    },

    /// Check system health and configuration.
    Doctor,

    /// Run a local substituter proxy for transparent nix integration.
    ///
    /// Starts an HTTP server implementing the nix binary cache protocol that
    /// batches narinfo queries and negotiates with the upstream ekapkgs server.
    /// Configure nix to use it: `substituters = http://localhost:PORT`
    Substituter {
        /// Port to bind the local proxy on.
        #[arg(short, long, default_value = "7422")]
        port: u16,

        /// Upstream ekapkgs server URL.
        #[arg(long)]
        upstream: Option<String>,
    },

    /// Run a command you don't have installed.
    ///
    /// Searches nixpkgs for packages that provide the given command,
    /// lets you pick one if there are multiple matches, and runs it.
    #[command(name = "wtf")]
    Wtf {
        /// The command to find and run.
        command_name: String,

        /// Arguments passed through to the command.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,

        /// Flake to resolve packages from (default: `nixpkgs`).
        #[arg(long, default_value = "nixpkgs")]
        flake: String,
    },

    /// Generate Nix package expressions for core-pkgs.
    Template {
        #[command(subcommand)]
        command: TemplateCommand,
    },

    /// Mount a FUSE filesystem at /usr/lib to serve shared libraries on-demand.
    Fuse {
        #[command(subcommand)]
        command: FuseCommand,
    },

    /// Use a package temporarily without installing it.
    ///
    /// Wraps `nix shell` to make a package available for a single command
    /// or interactive session. Nothing is persisted to the user profile.
    Try {
        /// Package names (resolved against nixpkgs by default).
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_packages))]
        packages: Vec<String>,

        /// Flake to resolve packages from (default: `nixpkgs`).
        #[arg(long, default_value = "nixpkgs")]
        flake: String,

        /// Command to run with the packages available. If omitted,
        /// opens an interactive shell.
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },

    /// Generate shell completions.
    Completions {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
pub enum LeaseCommand {
    /// Lend this machine's Nix builder and print a one-time ticket.
    ///
    /// The borrower's builds run here as an untrusted Nix user, in the Nix
    /// sandbox. Until the lease ends, the borrower can also read any path in
    /// this machine's Nix store. Runs until the lease expires or Ctrl-C.
    Grant {
        /// How long the lease lasts (e.g. 30m, 2h, 1d).
        #[arg(long, default_value = "1h")]
        ttl: String,

        /// Builds the borrower may run here at once (default: this
        /// machine's `max-jobs`).
        #[arg(long, short)]
        jobs: Option<u32>,

        /// System types to offer (default: `system` and `extra-platforms`).
        #[arg(long, value_delimiter = ',')]
        systems: Vec<String>,

        /// System features to offer (default: `system-features`).
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,

        /// Relay server to use instead of the public n0 relays, e.g. a
        /// self-hosted `iroh-relay`. Repeat for more than one. The ticket
        /// carries them, so the borrower uses them too.
        #[arg(long = "relay", value_name = "URL", conflicts_with = "no_relay")]
        relays: Vec<String>,

        /// Don't use relays; the borrower must reach this machine directly
        /// (same LAN, VPN, or a forwarded port).
        #[arg(long)]
        no_relay: bool,
    },

    /// Redeem a lease ticket and build on the lender.
    ///
    /// With a command after `--`, runs it with the lease as Nix's builder
    /// and ends the lease when it exits. Without one, prints a `--builders`
    /// argument and keeps the lease open until Ctrl-C.
    Connect {
        /// The ticket from `ekapkgs lease grant`. Omit it or pass `-` to
        /// read it from stdin, which keeps it out of the process list.
        ticket: Option<String>,

        /// Unix socket to expose the lease on (default:
        /// `$XDG_RUNTIME_DIR/ekapkgs/lease-<lender>.sock`).
        #[arg(long)]
        socket: Option<std::path::PathBuf>,

        /// Relay server to use (default: the relays listed in the ticket).
        /// Repeat for more than one.
        #[arg(long = "relay", value_name = "URL", conflicts_with = "no_relay")]
        relays: Vec<String>,

        /// Don't use relays; connect to the lender's direct addresses only.
        #[arg(long)]
        no_relay: bool,

        /// Command to run with the lease as its builder (e.g.
        /// `nix build .#foo`).
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum CacheCommand {
    /// Register a named cache.
    Add {
        /// Short name for the cache (e.g., "mycache").
        name: String,

        /// Cache URL (e.g., "http://localhost:8080").
        url: String,
    },

    /// Remove a named cache.
    Remove {
        /// Cache name to remove.
        name: String,
    },

    /// List configured caches.
    List,

    /// Push store paths or packages to a binary cache.
    Push {
        /// Cache name or URL. If omitted, uses the primary cache or EKAPKGS_CACHE_URL.
        #[arg(long)]
        cache: Option<String>,

        /// Store paths or installables to push.
        paths: Vec<String>,

        /// Transfer only sources and derivation graph (for low-bandwidth links).
        /// The remote machine rebuilds from source instead of receiving built NARs.
        #[arg(long)]
        sources_only: bool,
    },

    /// Pull (pre-fetch) store paths from a binary cache.
    Pull {
        /// Cache name or URL. If omitted, uses the primary cache or EKAPKGS_CACHE_URL.
        #[arg(long)]
        cache: Option<String>,

        /// Store paths or installables to pull.
        paths: Vec<String>,
    },

    /// Pre-warm the cache by downloading the closure diff between two flake.lock versions.
    Warm {
        /// The installable to evaluate (e.g., `.#nixosConfigurations.prod`).
        installable: String,

        /// Git revision range for flake.lock diff (e.g., `HEAD~1..HEAD`).
        #[arg(long)]
        from_flake_lock_diff: Option<String>,

        /// Path to the old flake.lock file (alternative to --from-flake-lock-diff).
        #[arg(long)]
        old: Option<String>,

        /// Path to the new flake.lock file (default: ./flake.lock).
        #[arg(long)]
        new: Option<String>,

        /// Cache name (overrides config).
        #[arg(long)]
        cache: Option<String>,
    },

    /// Show cache server status (storage stats, deduplication, GC).
    Status {
        /// Cache name or URL. If omitted, uses the primary cache or EKAPKGS_CACHE_URL.
        #[arg(long)]
        cache: Option<String>,
    },

    /// Download historical cache status snapshots as CSV.
    History {
        /// Output file path for the CSV data.
        #[arg(short, long)]
        output: PathBuf,

        /// Cache name or URL. If omitted, uses the primary cache or EKAPKGS_CACHE_URL.
        #[arg(long)]
        cache: Option<String>,
    },

    /// Configure cache authentication.
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
}

#[derive(Subcommand)]
pub enum AuthCommand {
    /// Set a push token for a cache.
    Login {
        /// Cache name (as configured via `cache add`).
        cache: String,

        /// Bearer token for push access.
        #[arg(long)]
        token: String,
    },

    /// Remove stored credentials for a cache.
    Logout {
        /// Cache name.
        cache: String,
    },

    /// Show configured caches and auth status.
    Status,

    /// Mint a new push token from the server (requires admin token).
    Token {
        /// Cache name (as configured via `cache add`).
        cache: String,

        /// Admin token for minting push tokens.
        #[arg(long)]
        admin_token: String,

        /// Human-readable name for the minted token on the server.
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ClosureCommand {
    /// Show closure size breakdown.
    Size {
        /// The installable to analyze (e.g., `nixpkgs#hello`).
        installable: String,
    },

    /// Trace why a package depends on another.
    WhyDepends {
        /// The package to analyze.
        installable: String,

        /// The dependency to trace.
        dependency: String,
    },

    /// Diff two closures or derivations.
    ///
    /// When both arguments are `.drv` paths, performs a recursive derivation
    /// diff (similar to nix-diff) showing exactly why the builds differ.
    /// Otherwise delegates to `nix store diff-closures`.
    Diff {
        /// First installable, store path, or derivation (.drv) path.
        a: String,

        /// Second installable, store path, or derivation (.drv) path.
        b: String,

        /// Maximum recursion depth for derivation diffs.
        #[arg(long)]
        depth: Option<usize>,
    },

    /// Generate a Software Bill of Materials (SBOM) for a closure.
    ///
    /// Produces a CycloneDX 1.7 JSON document listing all packages in
    /// the runtime closure with dependency relationships. For ekaos
    /// system closures, enriches components with authoritative metadata
    /// (license, role, provenance) from the embedded package manifest.
    Sbom {
        /// The installable to generate an SBOM for (e.g., `nixpkgs#hello`
        /// or `.#config.system.build.toplevel`).
        installable: String,

        /// Output format.
        #[arg(long, value_enum, default_value = "cyclonedx")]
        format: SbomFormat,

        /// Include build-time dependencies (default: runtime only).
        #[arg(long)]
        buildtime: bool,

        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Create a Docker image from a nix closure.
    ///
    /// Builds the installable, then uses `dockerTools.streamLayeredImage`
    /// to produce a layered Docker image containing its runtime closure.
    /// By default the result is piped into `docker load`; use `--output`
    /// to write a tarball instead.
    Docker {
        /// The installable to containerize (e.g., `nixpkgs#hello`).
        installable: String,

        /// Docker image name (default: derived from the installable).
        #[arg(long)]
        name: Option<String>,

        /// Docker image tag.
        #[arg(long, default_value = "latest")]
        tag: String,

        /// Entrypoint for the container. If omitted, auto-detected from
        /// `meta.mainProgram` when possible.
        #[arg(long)]
        entrypoint: Option<String>,

        /// Default command passed to the entrypoint.
        #[arg(long)]
        cmd: Option<Vec<String>>,

        /// Write the image tarball to a file instead of loading into Docker.
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Diff two closures and show package changes.
    ///
    /// Builds both installables, compares their runtime closures by
    /// package name, and reports added, removed, and changed packages.
    /// Useful for reviewing what changed between system generations
    /// or flake input updates.
    SbomDiff {
        /// The old installable or store path.
        old: String,

        /// The new installable or store path.
        new: String,

        /// Output format.
        #[arg(long, value_enum, default_value = "text")]
        format: SbomDiffFormat,

        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },
}

#[derive(Clone, clap::ValueEnum)]
pub enum SbomFormat {
    /// CycloneDX 1.7 JSON.
    Cyclonedx,
    /// CSV for quick inspection.
    Csv,
}

#[derive(Clone, clap::ValueEnum)]
pub enum SbomDiffFormat {
    /// Human-readable text summary (default).
    Text,
    /// JSON with structured change records.
    Json,
    /// CSV for quick inspection.
    Csv,
}

#[derive(Subcommand)]
pub enum StoreCommand {
    /// Garbage collect the nix store.
    Gc {
        /// Delete paths older than this duration (e.g., `30d`, `7d`).
        #[arg(long)]
        older_than: Option<String>,

        /// Only show what would be deleted.
        #[arg(long)]
        dry_run: bool,
    },

    /// Optimize the store by deduplicating via hardlinks.
    Optimize,

    /// Verify store integrity.
    Verify {
        /// Check all paths in the store.
        #[arg(long)]
        all: bool,

        /// Attempt to repair invalid paths.
        #[arg(long)]
        repair: bool,

        /// Minimum number of valid signatures required.
        #[arg(long)]
        sigs_needed: Option<u32>,
    },
}

#[derive(Subcommand)]
pub enum FlakeCommand {
    /// Pretty-print flake outputs tree.
    Show {
        /// Flake reference (default: current directory).
        #[arg(default_value = ".")]
        flake_ref: String,
    },

    /// Show flake input dependency tree.
    Metadata {
        /// Flake reference (default: current directory).
        #[arg(default_value = ".")]
        flake_ref: String,
    },

    /// Update a flake input and show closure size diff.
    UpdateDiff {
        /// The flake input to update.
        input: String,

        /// Installable to evaluate for closure comparison (default: `.`).
        #[arg(long, default_value = ".")]
        installable: String,
    },
}

#[derive(Subcommand)]
pub enum RegistryCommand {
    /// List all flake registry entries.
    List,

    /// Add or replace a flake in the user registry.
    Add {
        /// Flake reference to map from (e.g., `nixpkgs`).
        from: String,

        /// Flake reference to map to (e.g., `github:NixOS/nixpkgs`).
        to: String,

        /// Registry file to operate on (default: user registry).
        #[arg(long)]
        registry: Option<String>,
    },

    /// Remove a flake from the user registry.
    Remove {
        /// Flake reference to remove (e.g., `nixpkgs`).
        entry: String,

        /// Registry file to operate on (default: user registry).
        #[arg(long)]
        registry: Option<String>,
    },

    /// Pin a flake to its current version.
    Pin {
        /// Flake reference to pin (e.g., `nixpkgs`).
        entry: String,

        /// Registry file to operate on (default: user registry).
        #[arg(long)]
        registry: Option<String>,
    },

    /// Unpin a flake by removing its user registry entry.
    ///
    /// After unpinning, the flake reference falls through to the
    /// system or global registry, restoring the default (floating)
    /// resolution.
    Unpin {
        /// Flake reference to unpin (e.g., `nixpkgs`).
        entry: String,

        /// Registry file to operate on (default: user registry).
        #[arg(long)]
        registry: Option<String>,
    },

    /// Resolve flake references using the registry.
    Resolve {
        /// Flake references to resolve.
        refs: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum HomeCommand {
    /// Build and activate the home configuration.
    Switch {
        /// The installable for the home configuration.
        ///
        /// When omitted, tries `.#config.home.build.activationPackage`
        /// (standalone eval) first, then falls back to
        /// `.#config.system.build.home` (full system eval).
        installable: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Build the home configuration without activating.
    Build {
        /// The installable for the home configuration.
        ///
        /// When omitted, tries `.#config.home.build.activationPackage`
        /// (standalone eval) first, then falls back to
        /// `.#config.system.build.home` (full system eval).
        installable: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Update flake inputs and rebuild the home configuration.
    ///
    /// Runs `nix flake update`, invalidates the store path index, and
    /// rebuilds the home configuration with the updated inputs.
    Update {
        /// The installable for the home configuration.
        ///
        /// When omitted, tries `.#config.home.build.activationPackage`
        /// (standalone eval) first, then falls back to
        /// `.#config.system.build.home` (full system eval).
        installable: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// List home configuration generations.
    Generations,

    /// Roll back to the previous home configuration generation.
    Rollback,

    /// Manage imperatively-installed home packages.
    Packages {
        #[command(subcommand)]
        command: HomePackagesCommand,
    },

    /// Manage user services.
    Services {
        #[command(subcommand)]
        command: HomeServicesCommand,
    },
}

#[derive(Subcommand)]
pub enum HomePackagesCommand {
    /// Add packages to the home configuration.
    Add {
        /// Package names or attribute paths (e.g., `alacritty`,
        /// `python311Packages.requests`).
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_packages))]
        packages: Vec<String>,

        /// Flake to resolve packages from (overrides manifest default).
        #[arg(long)]
        flake: Option<String>,
    },

    /// Remove packages from the home configuration.
    Remove {
        /// Package names to remove.
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_home_pkgs))]
        packages: Vec<String>,
    },

    /// Check if packages are present (in manifest or on PATH).
    ///
    /// Exits with code 0 if all packages are present, 1 otherwise.
    /// Checks the manifest first, then falls back to PATH lookup.
    Present {
        /// Package names to check.
        #[arg(required = true)]
        packages: Vec<String>,
    },

    /// Check if packages are missing (not in manifest and not on PATH).
    ///
    /// Exits with code 0 if all packages are missing, 1 otherwise.
    Missing {
        /// Package names to check.
        #[arg(required = true)]
        packages: Vec<String>,
    },

    /// List imperatively-installed packages.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Show provenance metadata (when added, by whom).
        ///
        /// Not `--verbose`: that is the global flag for log verbosity.
        #[arg(long)]
        provenance: bool,
    },

    /// Export the package manifest for syncing to another machine.
    Export {
        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Import a package manifest from another machine.
    Import {
        /// Path to the manifest file.
        file: String,

        /// Merge with existing packages instead of replacing.
        #[arg(long)]
        merge: bool,
    },
}

#[derive(Subcommand)]
pub enum HomeServicesCommand {
    /// Add a service to the manifest and activate it.
    Add {
        /// Service name (e.g., `openssh`, `my-api`).
        #[arg(add = ArgValueCompleter::new(compl::complete_services))]
        service: String,

        /// Use a well-known service template with sane defaults.
        ///
        /// Available templates: redis, postgres, mysql, mongodb,
        /// rabbitmq, nats, minio, nginx, caddy, memcached, clickhouse.
        #[arg(long)]
        template: Option<String>,

        /// Flake to resolve the service package from.
        #[arg(long)]
        flake: Option<String>,

        /// Set configuration options inline (e.g., `--set ports.http.port=8080`).
        /// Can be repeated. When used with --template, overrides template defaults.
        #[arg(long = "set", value_name = "KEY=VALUE")]
        sets: Vec<String>,

        /// Only update the manifest without building or activating.
        #[arg(long)]
        no_apply: bool,
    },

    /// Remove services from the manifest, stop and uninstall them.
    Remove {
        /// Service names to remove.
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_home_svcs))]
        services: Vec<String>,

        /// Only update the manifest without stopping or uninstalling.
        #[arg(long)]
        no_apply: bool,

        /// Also delete data directories (e.g., `~/.local/share/<service>/`).
        #[arg(long)]
        purge: bool,
    },

    /// Set a configuration option on a service.
    Set {
        /// Service name.
        service: String,

        /// Dot-separated option path (e.g., `ports.http.port`).
        key: String,

        /// Value to set (parsed according to the option's type).
        value: String,
    },

    /// Remove a configuration option, reverting to default.
    Unset {
        /// Service name.
        service: String,

        /// Dot-separated option path to remove.
        key: String,
    },

    /// Enable one or more disabled services in the manifest.
    Enable {
        /// Service names to enable.
        #[arg(required = true)]
        services: Vec<String>,
    },

    /// Disable services without removing their configuration.
    Disable {
        /// Service names to disable.
        #[arg(required = true)]
        services: Vec<String>,
    },

    /// Build service configurations and synchronize with the service manager.
    Apply {
        /// Show what would change without making changes.
        #[arg(long)]
        dry_run: bool,
    },

    /// Show the runtime status of managed services.
    Status {
        /// Show status for a specific service (default: all).
        service: Option<String>,

        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// View service logs.
    Logs {
        /// Service name.
        service: String,

        /// Follow log output.
        #[arg(short, long)]
        follow: bool,

        /// Number of lines to show.
        #[arg(short = 'n', long, default_value = "100")]
        lines: u32,

        /// Show logs since a time (e.g., `1h`, `today`).
        #[arg(long)]
        since: Option<String>,
    },

    /// Restart one or more running services.
    Restart {
        /// Service names to restart.
        #[arg(required = true)]
        services: Vec<String>,
    },

    /// List managed services.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Include disabled services.
        #[arg(long)]
        all: bool,
    },

    /// Show the full resolved configuration for a service.
    Inspect {
        /// Service name.
        service: String,

        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Validate the service manifest without building.
    Validate {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Export the service manifest.
    Export {
        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Import a service manifest.
    Import {
        /// Path to the manifest file.
        file: String,

        /// Merge with existing services instead of replacing.
        #[arg(long)]
        merge: bool,
    },

    /// Manage loginctl linger (required for services to persist beyond login).
    Linger {
        /// Enable linger for the current user.
        #[arg(long)]
        enable: bool,

        /// Disable linger for the current user.
        #[arg(long)]
        disable: bool,
    },

    /// Show available service options from the schema.
    Schema {
        /// Show options for a specific service.
        service: Option<String>,

        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Update services: re-resolve binaries to latest versions and restart.
    ///
    /// Re-runs `nix build` for each service's package to pick up newer
    /// versions from the flake inputs, regenerates unit files with the
    /// new store paths, and restarts affected services.
    ///
    /// Use `--schema-only` to only refresh the options schema cache
    /// without touching running services.
    Update {
        /// Flake reference to evaluate services from.
        #[arg(long, default_value = ".")]
        flake: String,

        /// Only refresh the service options schema, don't re-resolve
        /// binaries or restart services.
        #[arg(long)]
        schema_only: bool,

        /// Suppress stdout; only print to stderr on failure.
        #[arg(long = "silent")]
        silent: bool,
    },
}

#[derive(Subcommand)]
pub enum SystemCommand {
    /// Build the system configuration and activate it.
    ///
    /// Builds the system toplevel, updates the system profile, installs
    /// boot entries, and activates the new configuration.
    Switch {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Show which units activating would stop, start, restart or
        /// reload, without changing anything.
        #[arg(long)]
        dry_run: bool,

        /// Switch the system flake to a different channel (branch) before
        /// building. Requires `channel_input` and `channel_url` in the
        /// client config.
        #[arg(long)]
        channel: Option<String>,

        /// Force bootloader reinstallation during activation.
        #[arg(long)]
        install_bootloader: bool,

        /// Activate a specific specialisation of the system configuration.
        #[arg(long, short = 'c')]
        specialisation: Option<String>,

        /// Use an alternate system profile instead of the default.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Build and activate, but only add the boot entry without switching.
    ///
    /// The new configuration becomes the default boot entry but the
    /// running system is not changed until the next reboot.
    Boot {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Switch the system flake to a different channel (branch) before
        /// building.
        #[arg(long)]
        channel: Option<String>,

        /// Force bootloader reinstallation during activation.
        #[arg(long)]
        install_bootloader: bool,

        /// Activate a specific specialisation of the system configuration.
        #[arg(long, short = 'c')]
        specialisation: Option<String>,

        /// Use an alternate system profile instead of the default.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Build and activate without updating the profile or boot entry.
    ///
    /// Useful for testing a configuration without committing to it
    /// across reboots.
    Test {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Activate a specific specialisation of the system configuration.
        #[arg(long, short = 'c')]
        specialisation: Option<String>,

        /// Use an alternate system profile instead of the default.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Build the system configuration without activating.
    Build {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Use an alternate system profile instead of the default.
        ///
        /// When set, the built configuration is recorded in the named
        /// profile without activating.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Show what would change if the system were rebuilt.
    ///
    /// Builds the system configuration and diffs its closure against
    /// the currently running system (`/run/current-system`). Exits
    /// with code 0 if there are differences, 1 if the system is
    /// already up to date.
    Diff {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// List system generations.
    ListGenerations {
        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Use an alternate system profile instead of the default.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,
    },

    /// Roll back to a previous system generation.
    ///
    /// Without a generation number, rolls back to the immediately
    /// previous generation. With a generation number, rolls back to
    /// that specific generation.
    Rollback {
        /// Target generation number. If omitted, rolls back one step.
        generation: Option<u64>,

        /// Only show what would be done.
        #[arg(long)]
        dry_run: bool,

        /// Use an alternate system profile instead of the default.
        #[arg(long, short = 'p')]
        profile_name: Option<String>,
    },

    /// Remove boot entries for generations that no longer exist.
    ///
    /// After garbage-collecting old system generations with
    /// `ekapkgs store gc`, their boot entries remain on the ESP.
    /// This command removes those orphaned entries and their
    /// associated kernel/initrd/UKI files.
    ///
    /// Use `--gc` to run garbage collection first, removing old
    /// profile generations before pruning their boot entries.
    PruneBootEntries {
        /// Boot mount point (ESP or XBOOTLDR).
        #[arg(long, default_value = "/boot")]
        boot_mount: String,

        /// Run `nix-collect-garbage -d` before pruning to remove
        /// old generation profile links first.
        #[arg(long)]
        gc: bool,

        /// Only show what would be removed.
        #[arg(long)]
        dry_run: bool,
    },

    /// Check if system updates are available.
    ///
    /// Evaluates the system configuration and compares it against the
    /// running system without activating anything. Exits with code 0
    /// if updates are available, 1 if the system is up to date.
    /// Use `--json` for machine-readable output.
    UpdateCheck {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Update flake inputs and rebuild the system configuration.
    ///
    /// Runs `nix flake update`, invalidates the store path index, and
    /// rebuilds the system with the updated inputs.
    Update {
        /// The system configuration installable.
        ///
        /// When omitted, tries `.#ekaosConfigurations.<hostname>` first,
        /// then falls back to `.#config.system.build.toplevel`.
        installable: Option<String>,

        /// Extra arguments passed through to nix build.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },

    /// Manage imperatively-installed system packages.
    Packages {
        #[command(subcommand)]
        command: SystemPackagesCommand,
    },
}

#[derive(Subcommand)]
pub enum SystemPackagesCommand {
    /// Add packages to the system.
    Add {
        /// Package names or attribute paths (e.g., `htop`,
        /// `linuxPackages.perf`).
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_packages))]
        packages: Vec<String>,

        /// Flake to resolve packages from (overrides manifest default).
        #[arg(long)]
        flake: Option<String>,
    },

    /// Remove packages from the system.
    Remove {
        /// Package names to remove.
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_system_pkgs))]
        packages: Vec<String>,
    },

    /// Check if packages are present (in manifest or on PATH).
    ///
    /// Exits with code 0 if all packages are present, 1 otherwise.
    Present {
        /// Package names to check.
        #[arg(required = true)]
        packages: Vec<String>,
    },

    /// Check if packages are missing (not in manifest and not on PATH).
    ///
    /// Exits with code 0 if all packages are missing, 1 otherwise.
    Missing {
        /// Package names to check.
        #[arg(required = true)]
        packages: Vec<String>,
    },

    /// List imperatively-installed system packages.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Show provenance metadata (when added, by whom).
        ///
        /// Not `--verbose`: that is the global flag for log verbosity.
        #[arg(long)]
        provenance: bool,
    },

    /// Export the system package manifest.
    Export {
        /// Output file (default: stdout).
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Import a system package manifest.
    Import {
        /// Path to the manifest file.
        file: String,

        /// Merge with existing packages instead of replacing.
        #[arg(long)]
        merge: bool,
    },
}

#[derive(Subcommand)]
pub enum EnvCommand {
    /// Initialize a new environment in the current directory.
    ///
    /// Creates a `.ekapkgs-env.toml` manifest in the current directory.
    Init {
        /// Default flake for packages.
        #[arg(long, default_value = "nixpkgs")]
        flake: String,
    },

    /// Add packages to the directory environment.
    Add {
        /// Package names or attribute paths.
        #[arg(required = true, add = ArgValueCompleter::new(compl::complete_packages))]
        packages: Vec<String>,

        /// Flake to resolve packages from (overrides manifest default).
        #[arg(long)]
        flake: Option<String>,
    },

    /// Remove packages from the directory environment.
    Remove {
        /// Package names to remove.
        #[arg(required = true)]
        packages: Vec<String>,
    },

    /// Add a flake dev shell to the environment.
    ///
    /// Multiple flakes can be composed — their dev shell outputs are
    /// merged into a single profile.
    #[command(name = "flake-add")]
    FlakeAdd {
        /// Flake reference (e.g., `.`, `github:user/repo`, `path:../other`).
        #[arg(name = "ref")]
        ref_: String,

        /// Dev shell attribute to use (default: `default`).
        #[arg(long, default_value = "default")]
        devshell: String,

        /// Pin to a specific revision.
        #[arg(long)]
        rev: Option<String>,

        /// Override a flake input (can be repeated, format: `name=flakeref`).
        #[arg(long = "override-input", value_name = "NAME=REF")]
        override_inputs: Vec<String>,
    },

    /// Remove a flake dev shell from the environment.
    #[command(name = "flake-remove")]
    FlakeRemove {
        /// Flake reference to remove.
        #[arg(name = "ref")]
        ref_: String,
    },

    /// Pin a flake to a specific revision.
    #[command(name = "flake-pin")]
    FlakePin {
        /// Flake reference to pin.
        #[arg(name = "ref")]
        ref_: String,

        /// Revision to pin to. If omitted, pins to the currently resolved revision.
        #[arg(long)]
        rev: Option<String>,
    },

    /// Manage dev-shell-scoped services via process-compose.
    Services {
        #[command(subcommand)]
        command: EnvServicesCommand,
    },

    /// List packages and flakes in the directory environment.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,

        /// Also show services from the dev shell's process-compose config.
        #[arg(long)]
        services: bool,
    },

    /// Show the status of the current directory environment.
    ///
    /// Reports whether an environment is active, its manifest path,
    /// trust status, and the number of packages and flakes.
    Status {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Rebuild the environment profile from the current manifest and flake state.
    Reload,

    /// Remove cached profiles and rendered environments for the current directory.
    ///
    /// Deletes the `.dev/` directory (if present) and the cached nix profile
    /// and rendered env scripts. Useful for cleaning up after removing a
    /// dev shell or to force a full rebuild.
    Clean,

    /// Allow the environment in the current directory.
    ///
    /// Marks the current manifest as trusted so the shell hook will
    /// activate it automatically.  Must be re-run after editing the
    /// manifest.
    Allow,

    /// Disallow the environment in the current directory.
    ///
    /// Removes trust so the shell hook will no longer auto-activate.
    Disallow,

    /// Print a shell hook for automatic environment activation.
    ///
    /// Add the output to your shell configuration (e.g., `.bashrc`,
    /// `.zshrc`) to automatically activate/deactivate directory
    /// environments when navigating with `cd`.
    Hook {
        /// Shell to generate the hook for.
        #[arg(value_enum)]
        shell: EnvHookShell,
    },

    /// Print the profile bin path for a directory (used by shell hooks).
    #[command(name = "_profile-bin", hide = true)]
    ProfileBin {
        /// Directory containing the environment manifest.
        dir: String,
    },

    /// Check if a directory environment is trusted (used by shell hooks).
    #[command(name = "_is-trusted", hide = true)]
    IsTrusted {
        /// Directory to check.
        dir: String,
    },

    /// Print a fingerprint of the environment files for change detection (used by shell hooks).
    #[command(name = "_fingerprint", hide = true)]
    Fingerprint {
        /// Directory to fingerprint.
        dir: String,
    },

    /// Rebuild the profile and print the bin path (used by shell hooks).
    #[command(name = "_reload", hide = true)]
    ReloadHook {
        /// Directory to reload.
        dir: String,
    },

    /// Check if a fresh dev shell env script exists and print its path (used by shell hooks).
    #[command(name = "_has-devshell", hide = true)]
    HasDevshell {
        /// Directory containing the environment manifest.
        dir: String,
        /// Shell type.
        #[arg(value_enum)]
        shell: EnvHookShell,
    },

    /// Render the dev shell environment and print the script path (used by shell hooks).
    #[command(name = "_render-env", hide = true)]
    RenderEnv {
        /// Directory containing the environment manifest.
        dir: String,
        /// Shell type to render for.
        #[arg(value_enum)]
        shell: EnvHookShell,
    },
}

#[derive(Subcommand)]
pub enum EnvServicesCommand {
    /// Add a service to the dev shell environment.
    Add {
        /// Service name.
        service: String,

        /// Use a well-known service template with sane defaults.
        #[arg(long)]
        template: Option<String>,

        /// Set configuration options inline (e.g., `--set command=valkey-server`).
        #[arg(long = "set", value_name = "KEY=VALUE")]
        sets: Vec<String>,
    },

    /// Remove a service from the dev shell environment.
    Remove {
        /// Service names to remove.
        #[arg(required = true)]
        services: Vec<String>,
    },

    /// List services in the dev shell environment.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Show status of dev shell services.
    Status {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Restart dev shell services.
    Restart {
        /// Service names to restart.
        #[arg(required = true)]
        services: Vec<String>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum EnvHookShell {
    Bash,
    Zsh,
    Fish,
}

#[derive(Subcommand)]
pub enum SearchCommand {
    /// Search packages by name or description.
    Packages {
        /// Search query (substring or regex). Use "" to list all packages.
        #[arg(default_value = "")]
        query: String,

        /// Flake reference to search (default: `nixpkgs`).
        #[arg(long, default_value = "nixpkgs")]
        flake: String,

        /// Output results as JSON.
        #[arg(long)]
        json: bool,

        /// Print only package attribute names, one per line (useful for scripting).
        #[arg(long)]
        names_only: bool,

        /// Maximum number of results (0 for unlimited).
        #[arg(long, default_value = "20")]
        limit: usize,
    },

    /// Search configuration options by name or description.
    Options {
        /// Search query (substring or regex).
        query: String,

        /// Flake reference containing the ekaos configuration.
        #[arg(long, default_value = ".")]
        flake: String,

        /// Output results as JSON.
        #[arg(long)]
        json: bool,

        /// Maximum number of results.
        #[arg(long, default_value = "20")]
        limit: usize,
    },

    /// Search for files across packages.
    Files {
        /// File name or path pattern to search for.
        query: String,

        /// Output results as JSON.
        #[arg(long)]
        json: bool,

        /// Print only package names, one per line (useful for scripting).
        #[arg(long)]
        names_only: bool,

        /// Maximum number of results.
        #[arg(long, default_value = "20")]
        limit: usize,
    },

    /// Update search indexes.
    ///
    /// Regenerates local search indexes by evaluating the flake.
    /// Use `--remote` to download pre-built indexes instead.
    Update {
        /// Flake reference to index (default: `nixpkgs`).
        #[arg(long, default_value = "nixpkgs")]
        flake: String,

        /// Download pre-built indexes from this URL instead of generating locally.
        #[arg(long)]
        remote: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum TemplateCommand {
    /// Generate a stdenv (autotools/make) package expression.
    Stdenv {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a CMake package expression.
    Cmake {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Meson package expression.
    Meson {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Rust package expression (buildRustPackage).
    Rust {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Go package expression (buildGoModule).
    Go {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Python package expression (buildPythonPackage).
    Python {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Auto-detect the project type from source files.
    Auto {
        #[command(flatten)]
        opts: TemplateOpts,
    },
}

#[derive(clap::Args)]
pub struct TemplateOpts {
    /// Output path for the generated expression. If a directory is given,
    /// writes `default.nix` inside it (and `auto` detects from that directory).
    #[arg(default_value = "default.nix")]
    pub path: String,

    /// Package name.
    #[arg(long)]
    pub pname: Option<String>,

    /// Package version.
    #[arg(long)]
    pub version: Option<String>,

    /// Short description for meta.description.
    #[arg(long)]
    pub description: Option<String>,

    /// Fetch source from a URL (GitHub/GitLab). With `auto`, the downloaded
    /// source is used to detect the project type.
    #[arg(long)]
    pub from_url: Option<String>,

    /// Force the forge type when the domain is not github.com or gitlab.com
    /// (e.g., for self-hosted instances).
    #[arg(long, value_enum)]
    pub forge: Option<ForgeType>,

    /// Print to stdout instead of writing a file.
    #[arg(long)]
    pub stdout: bool,

    /// License (nixpkgs short name, e.g., `mit`, `gpl3Plus`).
    #[arg(long)]
    pub license: Option<String>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ForgeType {
    Github,
    Gitlab,
}

#[derive(Subcommand)]
pub enum FuseCommand {
    /// Mount the FUSE filesystem.
    Mount {
        /// Mount point.
        #[arg(long, default_value = "/usr/lib")]
        mountpoint: String,

        /// Run in foreground (don't daemonize).
        #[arg(long)]
        foreground: bool,

        /// Upstream cache URL (overrides config).
        #[arg(long)]
        upstream: Option<String>,
    },

    /// Unmount the FUSE filesystem.
    Unmount {
        /// Mount point to unmount.
        #[arg(long, default_value = "/usr/lib")]
        mountpoint: String,
    },

    /// Show status of the FUSE mount.
    Status {
        /// Mount point to check.
        #[arg(long, default_value = "/usr/lib")]
        mountpoint: String,
    },
}

#[derive(Subcommand)]
pub enum StatusCommand {
    /// Show all managed services across scopes (home, env, system).
    Services {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, clap::ValueEnum)]
pub enum ActivationMode {
    Switch,
    Boot,
    Test,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::Cli;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// A subcommand argument with the same id as the global `verbose`
    /// count made clap panic when the matches were read.
    #[test]
    fn packages_list_flags_do_not_clash_with_global_verbosity() {
        for args in [
            &["ekapkgs", "home", "packages", "list", "--provenance"][..],
            &["ekapkgs", "-v", "home", "packages", "list"],
            &[
                "ekapkgs",
                "system",
                "packages",
                "list",
                "--provenance",
                "-q",
            ],
            &["ekapkgs", "system", "packages", "list", "-vv"],
        ] {
            Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
    }
}
