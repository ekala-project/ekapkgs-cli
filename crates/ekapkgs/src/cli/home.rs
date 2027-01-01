use clap::Subcommand;
use clap_complete::engine::ArgValueCompleter;

use crate::completions as compl;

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
