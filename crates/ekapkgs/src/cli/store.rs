use clap::Subcommand;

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
