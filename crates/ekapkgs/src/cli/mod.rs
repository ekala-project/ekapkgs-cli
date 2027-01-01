use clap::{Parser, Subcommand};
#[allow(unused_imports)]
use clap_complete::engine::ArgValueCompleter;

#[allow(unused_imports)]
use crate::completions as compl;

mod cache;
mod closure;
mod env;
mod flake;
mod fuse;
mod home;
mod lease;
mod registry;
mod search;
mod store;
mod system;
mod template;

pub use cache::{AuthCommand, CacheCommand};
pub use closure::{ClosureCommand, SbomDiffFormat, SbomFormat};
pub use env::{EnvCommand, EnvHookShell, EnvServicesCommand};
pub use flake::FlakeCommand;
pub use fuse::FuseCommand;
pub use home::{HomeCommand, HomePackagesCommand, HomeServicesCommand};
pub use lease::LeaseCommand;
pub use registry::RegistryCommand;
pub use search::SearchCommand;
pub use store::StoreCommand;
pub use system::{SystemCommand, SystemPackagesCommand};
pub use template::{ForgeType, TemplateCommand};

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
