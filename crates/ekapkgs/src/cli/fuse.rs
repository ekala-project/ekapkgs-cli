use clap::Subcommand;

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
