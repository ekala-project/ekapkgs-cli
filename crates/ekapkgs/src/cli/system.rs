use clap::Subcommand;
use clap_complete::engine::ArgValueCompleter;

use crate::completions as compl;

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
