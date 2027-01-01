use ekapkgs_nix::NixCommand;

/// Execute `ekapkgs shell` by delegating to `nix shell`.
pub fn execute(installables: &[String], extra: &[String]) -> color_eyre::Result<()> {
    let pkgs = installables.join(", ");
    tracing::info!("Entering shell with {pkgs}");

    let cmd = NixCommand::new(&["shell"]).args(installables).args(extra);

    let err = cmd.exec().unwrap_err();
    Err(err.into())
}
