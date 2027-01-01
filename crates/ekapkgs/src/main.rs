mod background_apply;
mod build_closure;
mod cas_pull;
mod chunk_store;
mod cli;
mod commands;
mod completions;
mod config;
mod dirs;
mod download;
mod env_manifest;
mod index_cache;
mod manifest;
mod manifest_entry;
mod negotiate;
mod package_validate;
mod prefetch;
mod process;
pub mod service_schema;
pub mod service_templates;
mod soname_index;
mod store_path_index;
mod symlink_dir;
mod systemd_user;

use clap::{CommandFactory, Parser};

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    // tonic's TLS uses rustls' process-wide crypto provider. A workspace
    // build also enables aws-lc-rs (for the server), and with two providers
    // compiled in rustls can't pick one and panics, so pick ring here.
    // Fails only if a provider is already installed, which is fine.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Dynamic completions: when the shell invokes us with COMPLETE=<shell>,
    // serve completions and exit. This must run before Cli::parse().
    clap_complete::CompleteEnv::with_factory(cli::Cli::command).complete();

    let args = cli::Cli::parse();

    if let cli::Command::Completions { shell } = &args.command {
        clap_complete::generate(
            *shell,
            &mut cli::Cli::command(),
            "ekapkgs",
            &mut std::io::stdout(),
        );
        return Ok(());
    }

    ekapkgs_ui::logging::init(&args.verbose);

    // Before any nix command runs. A config that fails to load is reported
    // by the command that needs it.
    if let Ok(config) = config::ClientConfig::load() {
        ekapkgs_nix::iets::configure(config.defaults.evaluator);
    }

    commands::run(args.command)
}
