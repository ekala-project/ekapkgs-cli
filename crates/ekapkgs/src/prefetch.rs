//! Pulling store paths from an ekapkgs cache.
//!
//! Every pull goes the same way: split the paths into local and missing,
//! negotiate the missing ones with the cache, download what it has (CAS
//! chunks, then a gRPC NAR stream, then HTTP for anything left), and let
//! the caller report the rest.

use std::collections::HashSet;

use ekapkgs_nix::installable::Installable;
use ekapkgs_nix::store;
use ekapkgs_protocol::ekapkgs::v1::NegotiateResponse;

use crate::build_closure::Goal;
use crate::config::ClientConfig;
use crate::download::LocalPaths;
use crate::negotiate::Client;

/// What a pull found on the cache.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PullStats {
    /// Missing paths the cache had, all of which were downloaded.
    pub available: usize,
    /// Missing paths the cache does not have.
    pub unavailable: usize,
}

/// Pre-fetch an installable's closure from the primary cache, if one is
/// configured, showing `spinner_msg` while the closure is evaluated.
///
/// Evaluation failures are not fatal: they are logged at debug level and the
/// caller's own build or nix invocation reports the real error. Download
/// failures propagate.
pub fn prefetch_installable(
    config: &ClientConfig,
    installable: &Installable,
    goal: Goal,
    spinner_msg: &str,
) -> color_eyre::Result<()> {
    let Some(cache) = config.primary_cache() else {
        return Ok(());
    };
    let spinner = ekapkgs_ui::progress::spinner(spinner_msg);
    let closure = crate::build_closure::build_closure_paths(&cache.url, installable, goal);
    spinner.finish_and_clear();
    match closure {
        Ok(paths) => {
            prefetch_closure(config, &paths)?;
        },
        Err(e) => tracing::debug!("skipping cache prefetch for {installable}: {e}"),
    }
    Ok(())
}

/// Pre-fetch missing closure paths from the primary cache.
///
/// Returns the number of paths fetched; 0 if no cache is configured.
pub fn prefetch_closure(
    config: &ClientConfig,
    closure_paths: &[String],
) -> color_eyre::Result<usize> {
    let Some(cache) = config.primary_cache() else {
        return Ok(0);
    };
    let rt = tokio::runtime::Runtime::new()?;
    let stats = rt.block_on(prefetch_paths(
        &cache.url,
        config.defaults.max_parallel_downloads,
        closure_paths,
    ))?;
    report_fallback(stats);
    Ok(stats.available)
}

/// Log the paths a build will leave to nix.
pub fn report_fallback(stats: PullStats) {
    if stats.unavailable > 0 {
        tracing::info!(
            "{} paths not on cache, falling back to nix",
            stats.unavailable
        );
    }
}

/// Download whichever of `paths` are missing locally from the cache at
/// `server_url`.
///
/// The caller decides how to report paths the cache lacks
/// ([`PullStats::unavailable`]).
pub async fn prefetch_paths(
    server_url: &str,
    max_parallel: usize,
    paths: &[String],
) -> color_eyre::Result<PullStats> {
    let (have, want) = store::partition_local(paths)?;
    if want.is_empty() {
        tracing::info!("All {} paths already in local store", have.len());
        return Ok(PullStats::default());
    }
    let mut client = crate::negotiate::connect(server_url).await?;
    fetch_missing(&mut client, server_url, max_parallel, have, want).await
}

/// Download the runtime closures of `roots` from the cache at `server_url`.
///
/// The closures come from the server's narinfo references (one
/// closure-expanded negotiate), so build-time dependencies are never
/// considered. Roots already present locally need nothing: a valid path's
/// closure is always valid.
pub async fn pull_closure(
    server_url: &str,
    max_parallel: usize,
    roots: &[String],
) -> color_eyre::Result<PullStats> {
    let (local_roots, missing_roots) = store::partition_local(roots)?;
    if missing_roots.is_empty() {
        tracing::info!("All {} paths already in local store", local_roots.len());
        return Ok(PullStats::default());
    }

    let mut client = crate::negotiate::connect(server_url).await?;

    let spinner = ekapkgs_ui::progress::spinner("Resolving runtime closure...");
    let closure = crate::negotiate::negotiate(
        &mut client,
        store::store_path_hashes(&missing_roots),
        Vec::new(),
        true,
    )
    .await;
    spinner.finish_and_clear();
    let closure_paths =
        crate::build_closure::runtime_closure_paths(&missing_roots, &closure?.available);

    let (have, want) = store::partition_local(&closure_paths)?;
    if want.is_empty() {
        tracing::info!("All {} paths already in local store", have.len());
        return Ok(PullStats::default());
    }
    fetch_missing(&mut client, server_url, max_parallel, have, want).await
}

/// Negotiate `want` (with `have` already local) and download what the
/// cache has.
async fn fetch_missing(
    client: &mut Client,
    server_url: &str,
    max_parallel: usize,
    have: Vec<String>,
    want: Vec<String>,
) -> color_eyre::Result<PullStats> {
    tracing::info!(
        "Closure: {} paths ({} in local store, {} to fetch)",
        have.len() + want.len(),
        have.len(),
        want.len()
    );

    let want_hashes = store::store_path_hashes(&want);
    let have_hashes = store::store_path_hashes(&have);
    let local: LocalPaths = have
        .iter()
        .filter_map(|p| Some((store::store_path_hash(p)?.to_owned(), p.clone())))
        .collect();

    let spinner = ekapkgs_ui::progress::spinner("Negotiating with cache...");
    let response =
        crate::negotiate::negotiate(client, want_hashes.clone(), have_hashes.clone(), false).await;
    spinner.finish_and_clear();
    let response = response?;

    let stats = PullStats {
        available: response.available.len(),
        unavailable: response.unavailable.len(),
    };

    if stats.available > 0 {
        tracing::info!(
            "{} paths to download ({} download, {} unpacked)",
            stats.available,
            ekapkgs_ui::format::format_bytes(response.total_download_size),
            ekapkgs_ui::format::format_bytes(response.total_nar_size),
        );

        import_with_fallback(
            client,
            server_url,
            &response,
            want_hashes,
            have_hashes,
            &local,
            max_parallel,
        )
        .await?;

        tracing::info!("Imported {} paths from cache", stats.available);
    }

    Ok(stats)
}

/// Three-tier import: CAS chunks → gRPC streaming → HTTP batch.
///
/// Each tier only handles the paths the previous tiers did not import.
async fn import_with_fallback(
    client: &mut Client,
    server_url: &str,
    response: &NegotiateResponse,
    want_hashes: Vec<String>,
    have_hashes: Vec<String>,
    local: &LocalPaths,
    max_parallel: usize,
) -> color_eyre::Result<()> {
    let all = response.available.len();
    let mut remaining: HashSet<String> = response
        .available
        .iter()
        .filter_map(|e| store::store_path_hash(&e.store_path).map(str::to_owned))
        .collect();

    // Tier 1: CAS chunk-based pull.
    if !response.ca_path_mappings.is_empty() {
        match crate::cas_pull::cas_pull(
            client,
            server_url,
            want_hashes,
            have_hashes,
            &response.available,
            max_parallel,
        )
        .await
        {
            Ok(left) if left.len() == remaining.len() => {
                tracing::debug!("CAS pull not available, falling back");
            },
            Ok(left) => remaining = left,
            Err(e) => {
                tracing::warn!("CAS pull failed: {e}, falling back");
            },
        }
    }
    if remaining.is_empty() {
        return Ok(());
    }

    // Tier 2: gRPC streaming.
    let narrowed;
    let rest = if remaining.len() == all {
        response
    } else {
        narrowed = crate::download::subset(response, &remaining);
        &narrowed
    };
    match crate::download::stream_and_import(client, rest, local).await {
        Ok(left) => remaining = left,
        Err(e) => {
            let is_unimplemented = e
                .downcast_ref::<tonic::Status>()
                .is_some_and(|s| s.code() == tonic::Code::Unimplemented);
            if !is_unimplemented {
                return Err(e);
            }
            tracing::debug!("Server does not support streaming, using HTTP downloads");
        },
    }
    if remaining.is_empty() {
        return Ok(());
    }

    // Tier 3: HTTP batch download.
    let rest = crate::download::subset(response, &remaining);
    crate::download::download_and_import(server_url, &rest, local, max_parallel).await
}
