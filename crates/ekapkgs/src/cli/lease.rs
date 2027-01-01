use clap::Subcommand;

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
