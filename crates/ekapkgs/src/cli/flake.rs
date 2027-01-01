use clap::Subcommand;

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
