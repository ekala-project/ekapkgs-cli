use clap::Subcommand;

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
