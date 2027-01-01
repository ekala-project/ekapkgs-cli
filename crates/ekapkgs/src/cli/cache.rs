use std::path::PathBuf;

use clap::Subcommand;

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
