use ekapkgs_nix::installable::Installable;
use ekapkgs_nix::{NixCommand, NixError};

use crate::config::ClientConfig;

/// Execute `ekapkgs build`.
///
/// If an ekapkgs cache is configured, uses the negotiation protocol to
/// download missing closure paths before building. Otherwise, falls back
/// to standard nix substitution.
pub fn execute(installable: &str, extra: &[String]) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;
    let inst = Installable::new(installable);

    // If we have a configured cache, try negotiated substitution.
    if config.primary_cache().is_some() {
        prefetch_outputs(&config, &inst, &format!("Building {installable}"))?;
    } else {
        tracing::info!("Building {installable} (no ekapkgs cache configured)");
    }

    // Final build — nix handles any remaining substitution.
    match NixCommand::new(&["build"])
        .arg(installable)
        .args(extra)
        .stream_with_monitor()
    {
        Ok(_) => {
            tracing::info!("Build complete");
            Ok(())
        },
        Err(NixError::Failed { status, .. }) => {
            // Nix's stderr was already printed by stream_with_monitor.
            Err(color_eyre::eyre::eyre!(
                "nix build failed (exit {})",
                crate::process::exit_code(status)
            ))
        },
        Err(e) => Err(e.into()),
    }
}

/// Download what the primary cache has of the paths needed to build
/// `inst`'s outputs, for `ekapkgs build` and `ekapkgs run`.
///
/// An unreachable cache or a failed download is only a warning: nix then
/// builds or substitutes the paths itself. Evaluation errors propagate.
/// `start_msg` is logged once the cache is known to be reachable.
pub(crate) fn prefetch_outputs(
    config: &ClientConfig,
    inst: &Installable,
    start_msg: &str,
) -> color_eyre::Result<()> {
    let Some(cache) = config.primary_cache() else {
        return Ok(());
    };
    let server_url = cache.url.as_str();
    let rt = tokio::runtime::Runtime::new()?;

    // Verify the cache server is reachable before doing expensive work.
    let server_ok = rt.block_on(async {
        let spinner = ekapkgs_ui::progress::spinner("Connecting to cache...");
        let result = crate::negotiate::check_server(server_url).await;
        spinner.finish_and_clear();
        result
    });
    if let Err(e) = server_ok {
        tracing::warn!("Cache unreachable, falling back to nix: {e}");
        return Ok(());
    }
    tracing::info!("{start_msg}");

    // Get the paths nix needs to build the outputs.
    let spinner = ekapkgs_ui::progress::spinner("Evaluating closure...");
    let closure_paths = crate::build_closure::build_closure_paths(
        server_url,
        inst,
        crate::build_closure::Goal::Outputs,
    );
    spinner.finish_and_clear();
    let closure_paths = closure_paths?;

    match rt.block_on(crate::prefetch::prefetch_paths(
        server_url,
        config.defaults.max_parallel_downloads,
        &closure_paths,
    )) {
        Ok(stats) => crate::prefetch::report_fallback(stats),
        Err(e) => tracing::warn!("Cache negotiation/download failed, falling back to nix: {e}"),
    }
    Ok(())
}
