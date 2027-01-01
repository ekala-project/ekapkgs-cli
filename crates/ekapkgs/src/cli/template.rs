use clap::Subcommand;

#[derive(Subcommand)]
pub enum TemplateCommand {
    /// Generate a stdenv (autotools/make) package expression.
    Stdenv {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a CMake package expression.
    Cmake {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Meson package expression.
    Meson {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Rust package expression (buildRustPackage).
    Rust {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Go package expression (buildGoModule).
    Go {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Generate a Python package expression (buildPythonPackage).
    Python {
        #[command(flatten)]
        opts: TemplateOpts,
    },

    /// Auto-detect the project type from source files.
    Auto {
        #[command(flatten)]
        opts: TemplateOpts,
    },
}

#[derive(clap::Args)]
pub struct TemplateOpts {
    /// Output path for the generated expression. If a directory is given,
    /// writes `default.nix` inside it (and `auto` detects from that directory).
    #[arg(default_value = "default.nix")]
    pub path: String,

    /// Package name.
    #[arg(long)]
    pub pname: Option<String>,

    /// Package version.
    #[arg(long)]
    pub version: Option<String>,

    /// Short description for meta.description.
    #[arg(long)]
    pub description: Option<String>,

    /// Fetch source from a URL (GitHub/GitLab). With `auto`, the downloaded
    /// source is used to detect the project type.
    #[arg(long)]
    pub from_url: Option<String>,

    /// Force the forge type when the domain is not github.com or gitlab.com
    /// (e.g., for self-hosted instances).
    #[arg(long, value_enum)]
    pub forge: Option<ForgeType>,

    /// Print to stdout instead of writing a file.
    #[arg(long)]
    pub stdout: bool,

    /// License (nixpkgs short name, e.g., `mit`, `gpl3Plus`).
    #[arg(long)]
    pub license: Option<String>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum ForgeType {
    Github,
    Gitlab,
}
