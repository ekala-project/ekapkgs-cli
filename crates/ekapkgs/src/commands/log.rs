use ekapkgs_nix::{NixCommand, NixError};

pub fn execute(installable: &str) -> color_eyre::Result<()> {
    match NixCommand::new(&["log"]).arg(installable).stream() {
        Ok(_) => Ok(()),
        // Nix's stderr went straight to the terminal; `stream` keeps none.
        Err(NixError::Failed { status, .. }) => Err(color_eyre::eyre::eyre!(
            "nix log failed (exit {})",
            status.code().unwrap_or(1)
        )),
        Err(e) => Err(e.into()),
    }
}
