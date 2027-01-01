use ekapkgs_nix::eval;
use ekapkgs_nix::installable::Installable;

use super::resolve_cache_for_action;
use crate::config::ClientConfig;

// --- pull ---

pub(super) fn cmd_pull(paths: &[String], cache_name: Option<&str>) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let (server_url, _token) = resolve_cache_for_action(&config, cache_name)?;

    // Resolve inputs to their own output paths. Their runtime closure comes
    // from the server's narinfo references, so build-time dependencies in the
    // derivation graph are never considered.
    let mut outputs = Vec::new();
    for input in paths {
        let inst = Installable::new(input);
        outputs.extend(eval::output_paths(&inst)?);
    }
    outputs.sort();
    outputs.dedup();

    let rt = tokio::runtime::Runtime::new()?;
    let stats = rt.block_on(crate::prefetch::pull_closure(
        &server_url,
        config.defaults.max_parallel_downloads,
        &outputs,
    ))?;
    warn_unavailable(stats);

    Ok(())
}

/// Warn about paths a pull or warm wanted that the cache lacks.
fn warn_unavailable(stats: crate::prefetch::PullStats) {
    if stats.unavailable > 0 {
        tracing::warn!("{} paths not available on cache", stats.unavailable);
    }
}

// --- warm ---

pub(super) fn cmd_warm(
    installable: &str,
    from_flake_lock_diff: Option<&str>,
    old_lock: Option<&str>,
    new_lock: Option<&str>,
    cache_name: Option<&str>,
) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let (server_url, _token) = resolve_cache_for_action(&config, cache_name)?;

    // Resolve old and new flake.lock contents.
    let (old_lock_content, new_lock_content) = if let Some(diff_range) = from_flake_lock_diff {
        // Parse "OLD..NEW" git range (e.g., "HEAD~1..HEAD").
        let (old_ref, new_ref) = diff_range.split_once("..").ok_or_else(|| {
            color_eyre::eyre::eyre!("invalid diff range: expected OLD..NEW, got {diff_range}")
        })?;
        let old = git_show_file(old_ref, "flake.lock")?;
        let new = git_show_file(new_ref, "flake.lock")?;
        (old, new)
    } else {
        let old_path = old_lock.ok_or_else(|| {
            color_eyre::eyre::eyre!("either --from-flake-lock-diff or --old is required")
        })?;
        let new_path = new_lock.unwrap_or("flake.lock");
        let old = std::fs::read_to_string(old_path)?;
        let new = std::fs::read_to_string(new_path)?;
        (old, new)
    };

    // Write the two lock files for `--reference-lock-file`.
    let temp_dir = tempfile::tempdir()?;
    let old_lock_path = temp_dir.path().join("flake.lock.old");
    let new_lock_path = temp_dir.path().join("flake.lock.new");
    std::fs::write(&old_lock_path, &old_lock_content)?;
    std::fs::write(&new_lock_path, &new_lock_content)?;

    // Evaluate closures at both flake.lock versions.
    let inst = Installable::new(installable);
    tracing::info!("Evaluating old closure...");
    let old_closure = eval::derivation_closure_paths_with_lock(&inst, &old_lock_path)?;
    tracing::info!("Evaluating new closure...");
    let new_closure = eval::derivation_closure_paths_with_lock(&inst, &new_lock_path)?;

    // Compute the diff: paths in new closure not in old closure.
    let old_set: std::collections::HashSet<&str> = old_closure.iter().map(String::as_str).collect();
    let diff_paths: Vec<&str> = new_closure
        .iter()
        .filter(|p| !old_set.contains(p.as_str()))
        .map(String::as_str)
        .collect();

    tracing::info!(
        "Closure diff: {} new paths ({} total in new, {} in old)",
        diff_paths.len(),
        new_closure.len(),
        old_closure.len(),
    );

    if diff_paths.is_empty() {
        tracing::info!("No new paths to warm");
        return Ok(());
    }

    let diff_paths: Vec<String> = diff_paths.into_iter().map(str::to_owned).collect();
    let rt = tokio::runtime::Runtime::new()?;
    let stats = rt.block_on(crate::prefetch::prefetch_paths(
        &server_url,
        config.defaults.max_parallel_downloads,
        &diff_paths,
    ))?;
    warn_unavailable(stats);

    Ok(())
}

/// Get a file's content at a specific git revision.
fn git_show_file(rev: &str, path: &str) -> color_eyre::Result<String> {
    let output = std::process::Command::new("git")
        .args(["show", &format!("{rev}:{path}")])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(color_eyre::eyre::eyre!(
            "git show {rev}:{path} failed: {stderr}"
        ));
    }

    Ok(String::from_utf8(output.stdout)?)
}
