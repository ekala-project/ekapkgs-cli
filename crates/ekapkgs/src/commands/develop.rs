use ekapkgs_nix::NixCommand;
use ekapkgs_nix::installable::Installable;

use crate::config::ClientConfig;

/// Execute `ekapkgs develop` — cache pre-fetch then exec into nix develop.
pub fn execute(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;
    let inst = Installable::new(installable);

    if config.primary_cache().is_some() {
        tracing::info!("Preparing dev environment for {installable}");
    }
    crate::prefetch::prefetch_installable(
        &config,
        &inst,
        crate::build_closure::Goal::Inputs,
        "Evaluating dev shell closure...",
    )?;

    // Exec into nix develop (replaces this process).
    let cmd = NixCommand::new(&["develop"]).arg(installable).args(extra);

    let err = cmd.exec().unwrap_err();
    Err(err.into())
}
