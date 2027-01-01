use clap::Subcommand;
use clap_complete::engine::ArgValueCompleter;

use crate::completions as compl;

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
