mod build;
mod cache;
mod closure;
mod deploy;
mod develop;
mod docker;
mod doctor;
mod drv_diff;
mod dry_run;
mod env;
mod flake;
mod fuse;
mod home;
mod lease;
mod log;
mod packages;
mod registry;
mod run;
mod sbom;
pub(crate) mod search;
mod shell;
mod status;
mod store;
mod substituter;
mod system;
mod template;
mod try_pkg;
mod wtf;

use crate::cli::Command;

pub fn run(command: Command) -> color_eyre::Result<()> {
    match command {
        Command::Build { installable, extra } => build::execute(&installable, &extra),
        Command::Run { installable, extra } => run::execute(&installable, &extra),
        Command::Shell { installable, extra } => shell::execute(&installable, &extra),
        Command::Develop { installable, extra } => develop::execute(&installable, &extra),
        Command::Deploy {
            installable,
            target_host,
            build_host,
            mode,
            dry_run,
        } => deploy::execute(
            &installable,
            &target_host,
            build_host.as_deref(),
            &mode,
            dry_run,
        ),
        Command::Home { command } => home::execute(command),
        Command::Lease { command } => lease::execute(command),
        Command::System { command } => system::execute(command),
        Command::Search { command } => search::execute(command),
        Command::Cache { command } => cache::execute(command),
        Command::Closure { command } => closure::execute(command),
        Command::Flake { command } => flake::execute(command),
        Command::Registry { command } => registry::execute(command),
        Command::Store { command } => store::execute(command),
        Command::Log { installable } => log::execute(&installable),
        Command::DryRun { installable, extra } => dry_run::execute(&installable, &extra),
        Command::Env { command } => env::execute(command),
        Command::Status { command } => status::execute(&command),
        Command::Doctor => doctor::execute(),
        Command::Substituter { port, upstream } => substituter::execute(port, upstream),
        Command::Wtf {
            command_name,
            args,
            flake,
        } => wtf::execute(&command_name, &args, &flake),
        Command::Template { command } => template::execute(command),
        Command::Fuse { command } => fuse::execute(command),
        Command::Try {
            packages,
            flake,
            command,
        } => try_pkg::execute(&packages, &flake, &command),
        Command::Completions { .. } => unreachable!("handled in main"),
    }
}

/// Update the flake inputs of the flake in the current directory, then
/// invalidate the store path index, which a new nixpkgs pin makes stale.
/// The first half of `system update` and `home update`.
fn update_flake_inputs() -> color_eyre::Result<()> {
    // Update flake inputs.
    tracing::info!("Updating flake inputs...");
    ekapkgs_nix::NixCommand::new(&["flake", "update"]).stream()?;

    // Invalidate the store path index — new nixpkgs pin means different
    // store paths.
    if let Ok(mut index) = crate::store_path_index::StorePathIndex::load() {
        index.invalidate();
        let _ = index.save();
        tracing::info!("Store path index invalidated");
    }
    Ok(())
}
