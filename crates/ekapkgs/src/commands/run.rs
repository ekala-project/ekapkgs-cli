use ekapkgs_nix::NixCommand;
use ekapkgs_nix::installable::Installable;

use crate::config::ClientConfig;

/// Execute `ekapkgs run` — negotiated substitution then exec into the result.
pub fn execute(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;
    let inst = Installable::new(installable);

    // Try negotiated substitution if a cache is configured.
    super::build::prefetch_outputs(&config, &inst, &format!("Running {installable}"))?;

    // Exec into nix run (replaces this process).
    let mut cmd = NixCommand::new(&["run"]).arg(installable);
    if !extra.is_empty() {
        cmd = cmd.arg("--").args(extra);
    }

    let err = cmd.exec().unwrap_err();
    Err(err.into())
}
