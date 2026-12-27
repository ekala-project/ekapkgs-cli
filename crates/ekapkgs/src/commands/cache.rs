use std::collections::{HashMap, HashSet};

use ekapkgs_nix::installable::Installable;
use ekapkgs_nix::{NixCommand, eval, store};
use futures::StreamExt;

use crate::build_closure::{runtime_closure_paths, store_path_hashes};
use crate::cli::{AuthCommand, CacheCommand};
use crate::config::ClientConfig;

/// Warn if a bearer token will be sent over plaintext HTTP.
fn warn_insecure_token(url: &str, token: Option<&str>) {
    if token.is_some()
        && !url.starts_with("https://")
        && !url.starts_with("http://localhost")
        && !url.starts_with("http://127.0.0.1")
        && !url.starts_with("http://[::1]")
    {
        tracing::warn!(
            "Sending bearer token over plaintext HTTP to {url}. Consider using HTTPS to protect \
             credentials."
        );
    }
}

fn require_cache<'a>(
    config: &'a ClientConfig,
    name: &str,
) -> color_eyre::Result<&'a crate::config::CacheConfig> {
    config.resolve_cache(name).ok_or_else(|| {
        color_eyre::eyre::eyre!(
            "cache {name:?} not found — add it with: ekapkgs cache add {name} <url>"
        )
    })
}

/// Resolve cache URL and token for push/pull operations.
///
/// Checks config first, then falls back to `EKAPKGS_CACHE_URL` env var
/// (useful for systemd post-build hooks that don't have a user config).
fn resolve_cache_for_action(
    config: &ClientConfig,
    name: Option<&str>,
) -> color_eyre::Result<(String, Option<String>)> {
    // Explicit cache name/URL provided.
    if let Some(name) = name {
        if let Some(cache) = config.resolve_cache(name) {
            let token = config.push_token(&cache.url);
            return Ok((cache.url.clone(), token));
        }
        // Treat as a raw URL if not a registered name.
        if name.contains("://") {
            let token = config.push_token(name);
            return Ok((name.to_owned(), token));
        }
        return Err(color_eyre::eyre::eyre!(
            "cache {name:?} not found — add it with: ekapkgs cache add {name} <url>"
        ));
    }

    // No cache specified — try env var, then primary cache.
    if let Ok(url) = std::env::var("EKAPKGS_CACHE_URL") {
        if !url.is_empty() {
            let token = config.push_token(&url);
            return Ok((url, token));
        }
    }

    if let Some(cache) = config.primary_cache() {
        let token = config.push_token(&cache.url);
        return Ok((cache.url.clone(), token));
    }

    Err(color_eyre::eyre::eyre!(
        "no cache configured — use --cache, set EKAPKGS_CACHE_URL, or run: ekapkgs cache add \
         <name> <url>"
    ))
}
pub fn execute(command: CacheCommand) -> color_eyre::Result<()> {
    match command {
        CacheCommand::Add { name, url } => cmd_add(&name, &url),
        CacheCommand::Remove { name } => cmd_remove(&name),
        CacheCommand::List => cmd_list(),
        CacheCommand::Push {
            paths,
            cache,
            sources_only,
        } => {
            if sources_only {
                cmd_push_sources(&paths, cache.as_deref())
            } else {
                cmd_push(&paths, cache.as_deref())
            }
        },
        CacheCommand::Pull { paths, cache } => cmd_pull(&paths, cache.as_deref()),
        CacheCommand::Warm {
            installable,
            from_flake_lock_diff,
            old,
            new,
            cache,
        } => cmd_warm(
            &installable,
            from_flake_lock_diff.as_deref(),
            old.as_deref(),
            new.as_deref(),
            cache.as_deref(),
        ),
        CacheCommand::Status { cache } => cmd_status(cache.as_deref()),
        CacheCommand::History { output, cache } => cmd_history(&output, cache.as_deref()),
        CacheCommand::Auth { command } => cmd_auth(command),
    }
}

// --- status ---

fn cmd_status(cache_name: Option<&str>) -> color_eyre::Result<()> {
    use ekapkgs_protocol::ekapkgs::v1::CacheStatusRequest;

    let config = ClientConfig::load()?;
    let (server_url, _token) = resolve_cache_for_action(&config, cache_name)?;

    let rt = tokio::runtime::Runtime::new()?;
    let response = rt.block_on(async {
        let mut client = crate::negotiate::connect(&server_url).await?;

        let resp = client
            .cache_status(tonic::Request::new(CacheStatusRequest {}))
            .await?;
        Ok::<_, color_eyre::Report>(resp.into_inner())
    })?;

    println!("Cache: {server_url}");
    println!("Backend: {}", response.backend);
    println!("Store paths: {}", response.store_paths);

    if response.backend == "castore" {
        let nar = response.total_nar_size;
        let chunk = response.chunk_bytes;
        let disk = response.disk_bytes;
        let fb = ekapkgs_ui::format::format_bytes;

        println!();
        println!("Content-addressed store:");
        println!("  Total NAR size (logical): {}", fb(nar));
        println!("  Chunk store size (deduped): {}", fb(chunk));
        if nar > 0 {
            let saved = nar.saturating_sub(chunk);
            let ratio = (saved as f64 / nar as f64) * 100.0;
            println!("  Space saved by dedup: {} ({ratio:.1}%)", fb(saved));
        }
        if disk > 0 && disk < chunk {
            println!("  Disk usage (after compression): {}", fb(disk));
            let saved = chunk - disk;
            let ratio = (saved as f64 / chunk as f64) * 100.0;
            println!("  Space saved by compression: {} ({ratio:.1}%)", fb(saved));
        }
        println!("  Unique chunks: {}", response.chunks);
        if response.inline_chunks > 0 {
            println!("    Inline (in SQLite): {}", response.inline_chunks);
        }
        if response.compressed_chunks > 0 {
            println!("    Compressed (zstd): {}", response.compressed_chunks);
        }

        println!("  Unique files: {}", response.unique_files);
        println!(
            "  File-chunk references: {}",
            response.total_file_chunk_refs
        );
    }

    print_gc(&response);

    if let Some(memory) = &response.memory {
        println!();
        print_memory(memory);
    }

    Ok(())
}

/// Print GC configuration, state, and eviction rates.
fn print_gc(response: &ekapkgs_protocol::ekapkgs::v1::CacheStatusResponse) {
    use ekapkgs_ui::format::{format_bytes as fb, format_duration_secs as fd};

    let has_gc_backend = matches!(response.backend.as_str(), "castore" | "filesystem");
    let counters = |indent: &str| {
        if response.gc_runs > 0 {
            println!(
                "{indent}Since server start: {} runs, {} paths, {} evicted",
                response.gc_runs,
                response.gc_paths_evicted,
                fb(response.gc_bytes_freed)
            );
        }
    };

    let Some(gc) = response.gc.as_ref().filter(|g| g.enabled) else {
        if response.gc.is_none() {
            // Older server: only the counters are available.
            if response.gc_runs > 0 {
                println!();
                println!("Garbage collection:");
                counters("  ");
            }
        } else if has_gc_backend {
            println!();
            println!("Garbage collection: disabled (no [storage.gc] in the server config)");
        }
        return;
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let ago = |t: u64| format!("{} ago", fd(now.saturating_sub(t)));
    let pct = |part: u64, whole: u64| {
        if whole == 0 {
            0.0
        } else {
            part as f64 / whole as f64 * 100.0
        }
    };

    println!();
    println!("Garbage collection:");
    println!(
        "  Max size: {}, evicts down to {} (rotates ~{} per run)",
        fb(gc.max_size),
        fb(gc.target_size),
        fb(gc.max_size.saturating_sub(gc.target_size)),
    );
    println!(
        "  Checked every {}; size is {}",
        fd(gc.interval_secs),
        gc.size_measure
    );

    if gc.last_check_unix == 0 {
        println!("  Current size: not checked yet");
    } else if gc.last_error.is_empty() || gc.current_size > 0 {
        let size = gc.current_size;
        let room = if size <= gc.max_size {
            format!("{} until GC", fb(gc.max_size - size))
        } else {
            format!("{} over the limit", fb(size - gc.max_size))
        };
        println!(
            "  Current size: {} ({:.0}% of max, {room}; checked {})",
            fb(size),
            pct(size, gc.max_size),
            ago(gc.last_check_unix),
        );
    }

    if gc.last_run_unix == 0 {
        println!("  Last run: none since server start");
    } else {
        println!(
            "  Last run: {}, evicted {} paths / {} in {:.1}s ({} -> {})",
            ago(gc.last_run_unix),
            gc.last_run_paths_evicted,
            fb(gc.last_run_bytes_freed),
            gc.last_run_duration_ms as f64 / 1000.0,
            fb(gc.last_run_size_before),
            fb(gc.last_run_size_after),
        );
    }

    // Eviction over trailing windows. The history may span less than the
    // window on a new server; say so instead of implying a full window.
    let window = |label: &str, window_secs: u64, covered: u64| {
        if covered >= window_secs {
            format!("last {label}")
        } else {
            format!("last {} of history", fd(covered))
        }
    };
    // With under a day of history both windows cover the same span, so only
    // the 7d line (which has the path count and rate) is printed.
    if gc.bytes_freed_24h_covered_secs >= 86_400 {
        println!("  Evicted (last 24h): {}", fb(gc.bytes_freed_24h));
    }
    let covered = gc.bytes_freed_7d_covered_secs;
    if covered > 0 {
        let mut line = format!(
            "  Evicted ({}): {}, {} paths",
            window("7d", 7 * 86_400, covered),
            fb(gc.bytes_freed_7d),
            gc.paths_evicted_7d,
        );
        // A rate from less than an hour of history is noise.
        if covered >= 3600 && gc.bytes_freed_7d > 0 {
            let per_day = gc.bytes_freed_7d as f64 * 86_400.0 / covered as f64;
            line.push_str(&format!("; ~{}/day", fb(per_day as u64)));
            let size = if gc.current_size > 0 {
                gc.current_size
            } else {
                gc.target_size
            };
            let turnover_secs = size as f64 / per_day * 86_400.0;
            line.push_str(&format!(
                ", full turnover every ~{}",
                fd(turnover_secs as u64)
            ));
        }
        println!("{line}");
    }
    counters("  ");

    if response.backend == "castore" && response.pack_bytes > 0 {
        println!(
            "  Unreclaimed pack bytes: {} of {} in packs ({:.1}%; packs are never compacted)",
            fb(response.pack_dead_bytes),
            fb(response.pack_bytes),
            pct(response.pack_dead_bytes, response.pack_bytes),
        );
    }
    if !gc.blocked_reason.is_empty() {
        println!("  Not at target: {}", gc.blocked_reason);
    }
    if !gc.last_error.is_empty() {
        println!("  Last check failed: {}", gc.last_error);
    }
}

/// Print the server's memory totals and per-structure breakdown.
fn print_memory(memory: &ekapkgs_protocol::ekapkgs::v1::MemoryStats) {
    let fb = ekapkgs_ui::format::format_bytes;

    println!("Server memory:");
    if memory.rss_bytes > 0 {
        println!(
            "  Resident: {} (anonymous {}, file-backed {}), peak {}",
            fb(memory.rss_bytes),
            fb(memory.rss_anon_bytes),
            fb(memory.rss_file_bytes),
            fb(memory.peak_rss_bytes),
        );
    }

    if let Some(a) = &memory.allocator {
        // jemalloc's `resident` is an upper bound (it counts pages that may
        // already have been purged), so it is shown as such and not
        // subtracted from the process totals.
        println!(
            "  Heap ({}): {} live in {} of pages, {} metadata; up to {} resident",
            a.name,
            fb(a.allocated_bytes),
            fb(a.active_bytes),
            fb(a.metadata_bytes),
            fb(a.resident_bytes),
        );
    } else if memory.rss_anon_bytes > 0 {
        // Without allocator stats, show how much anonymous memory the listed
        // components don't explain (limits counted at their maximum).
        let listed: u64 = memory
            .components
            .iter()
            .filter(|c| !c.name.contains("file-backed"))
            .map(|c| c.bytes)
            .sum();
        println!(
            "  Not attributed: at least {} of anonymous memory (allocator overhead or untracked)",
            fb(memory.rss_anon_bytes.saturating_sub(listed)),
        );
    }

    let width = memory
        .components
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    for c in &memory.components {
        let size = match (c.bytes, c.is_limit) {
            (0, true) => String::new(),
            (b, true) => format!("up to {}", fb(b)),
            (b, false) => fb(b),
        };
        let mut notes = Vec::new();
        // Limits explain their counts in `detail`.
        if c.entries > 0 && !c.is_limit {
            notes.push(format!("{} entries", c.entries));
        }
        if !c.detail.is_empty() {
            notes.push(c.detail.clone());
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!("  ({})", notes.join("; "))
        };
        println!("  {:<width$}  {size:>18}{notes}", c.name);
    }
}

// --- history ---

fn cmd_history(output: &std::path::Path, cache_name: Option<&str>) -> color_eyre::Result<()> {
    use std::io::Write;

    use ekapkgs_protocol::ekapkgs::v1::CacheHistoryRequest;

    let config = ClientConfig::load()?;
    let (server_url, _token) = resolve_cache_for_action(&config, cache_name)?;

    let rt = tokio::runtime::Runtime::new()?;
    let response = rt.block_on(async {
        let mut client = crate::negotiate::connect(&server_url).await?;

        let resp = client
            .cache_history(tonic::Request::new(CacheHistoryRequest {}))
            .await?;
        Ok::<_, color_eyre::Report>(resp.into_inner())
    })?;

    let snapshots = response.snapshots;
    if snapshots.is_empty() {
        println!("No history snapshots available yet (snapshots are recorded hourly).");
        return Ok(());
    }

    let mut file = std::fs::File::create(output)?;

    // CSV header
    writeln!(
        file,
        "timestamp,backend,store_paths,total_nar_size,chunks,chunk_bytes,unique_files,\
         total_file_chunk_refs,disk_bytes,inline_chunks,compressed_chunks,gc_runs,\
         gc_paths_evicted,gc_bytes_freed"
    )?;

    for s in &snapshots {
        writeln!(
            file,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            s.timestamp,
            s.backend,
            s.store_paths,
            s.total_nar_size,
            s.chunks,
            s.chunk_bytes,
            s.unique_files,
            s.total_file_chunk_refs,
            s.disk_bytes,
            s.inline_chunks,
            s.compressed_chunks,
            s.gc_runs,
            s.gc_paths_evicted,
            s.gc_bytes_freed,
        )?;
    }

    println!(
        "Wrote {} snapshots to {}",
        snapshots.len(),
        output.display()
    );

    Ok(())
}

// --- push ---

fn cmd_push(paths: &[String], cache_name: Option<&str>) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let (server_url, token) = resolve_cache_for_action(&config, cache_name)?;
    let base_url = server_url.trim_end_matches('/');
    warn_insecure_token(base_url, token.as_deref());

    let (top_level_paths, store_paths) = resolve_store_paths(paths)?;

    if store_paths.is_empty() {
        tracing::info!("Nothing to push");
        return Ok(());
    }

    // Compute total closure size up front.
    let store_paths: Vec<String> = store_paths.into_iter().collect();
    let total_closure_size = closure_nar_size(&store_paths);

    // Pre-push summary: list every top-level output with its individual size,
    // then a closure total.
    let mut sorted_top: Vec<_> = top_level_paths.iter().cloned().collect();
    sorted_top.sort();

    let mut top_level_total = 0u64;

    tracing::info!("Pushing to {base_url}:");
    for tl in &sorted_top {
        let (name, ver) = store::parse_store_path_name(tl);
        let pkg_name = if ver.is_empty() {
            name.to_owned()
        } else {
            format!("{name}-{ver}")
        };
        let size = single_nar_size(tl);
        top_level_total += size;
        tracing::info!("  {pkg_name} ({})", ekapkgs_ui::format::format_bytes(size),);
    }

    let n_outputs = sorted_top.len();
    let n_paths = store_paths.len();
    let suffix = if n_outputs == 1 { "" } else { "s" };
    tracing::info!(
        "{} in {n_outputs} output{suffix}, {} closure ({n_paths} paths)",
        ekapkgs_ui::format::format_bytes(top_level_total),
        ekapkgs_ui::format::format_bytes(total_closure_size),
    );

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let client = push_http_client()?;
        let bar = ekapkgs_ui::progress::item_bar(store_paths.len() as u64, "paths");

        let results = futures::stream::iter(store_paths.iter())
            .map(|path| {
                let client = client.clone();
                let base = base_url.to_owned();
                let token = token.clone();
                let path = path.clone();
                async move { push_single_path(&client, &base, token.as_deref(), &path).await }
            })
            .buffer_unordered(PUSH_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        let mut success = 0u64;
        let mut skipped = 0u64;
        let mut failed = 0u64;
        let mut total_nar = 0u64;
        let mut total_uploaded = 0u64;

        for result in results {
            match result {
                Ok(PushResult::Uploaded {
                    nar_size,
                    upload_size,
                }) => {
                    success += 1;
                    total_nar += nar_size;
                    total_uploaded += upload_size;
                    bar.inc(1);
                },
                Ok(PushResult::AlreadyExists) => {
                    skipped += 1;
                    bar.inc(1);
                },
                Err(e) => {
                    tracing::warn!("Push failed: {e:#}");
                    failed += 1;
                    bar.inc(1);
                },
            }
        }

        bar.finish_and_clear();

        if success > 0 {
            tracing::info!(
                "{success} paths uploaded ({} uploaded, {} closure)",
                ekapkgs_ui::format::format_bytes(total_uploaded),
                ekapkgs_ui::format::format_bytes(total_nar),
            );
        }
        if skipped > 0 {
            tracing::info!("{skipped} paths already on server");
        }
        if failed > 0 {
            tracing::warn!("{failed} paths failed to upload");
        }

        Ok::<(), color_eyre::Report>(())
    })?;

    Ok(())
}

/// Get the total NAR size across all paths using `nix path-info`.
fn closure_nar_size(paths: &[String]) -> u64 {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Info {
        #[serde(default)]
        nar_size: u64,
    }

    let mut total = 0u64;
    for chunk in paths.chunks(100) {
        let mut cmd = NixCommand::new(&["path-info", "--json"]);
        for p in chunk {
            cmd = cmd.arg(p);
        }
        if let Ok(output) = cmd.output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Ok(infos) = serde_json::from_str::<HashMap<String, Info>>(&stdout) {
                total += infos.values().map(|i| i.nar_size).sum::<u64>();
            }
        }
    }
    total
}

/// Get the NAR size of a single store path.
fn single_nar_size(path: &str) -> u64 {
    closure_nar_size(&[path.to_owned()])
}

// --- push --sources-only ---

fn cmd_push_sources(paths: &[String], cache_name: Option<&str>) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let (server_url, token) = resolve_cache_for_action(&config, cache_name)?;
    let base_url = server_url.trim_end_matches('/');
    warn_insecure_token(base_url, token.as_deref());

    for input in paths {
        let inst = Installable::new(input);

        // 1. Get the derivation graph JSON (compressed for transfer).
        tracing::info!("Evaluating derivation graph for {input}...");
        let drv_graph_json = eval::derivation_graph_json(&inst)?;
        let drv_graph_compressed = zstd::bulk::compress(&drv_graph_json, 3)
            .map_err(|e| color_eyre::eyre::eyre!("zstd compress failed: {e}"))?;

        tracing::info!(
            "Derivation graph: {} ({} compressed)",
            ekapkgs_ui::format::format_bytes(drv_graph_json.len() as u64),
            ekapkgs_ui::format::format_bytes(drv_graph_compressed.len() as u64),
        );

        // 2. Identify FOD (fixed-output derivation) paths.
        let fod_paths = eval::extract_fod_paths(&inst)?;
        tracing::info!(
            "Found {} fixed-output derivations (sources)",
            fod_paths.len()
        );

        if fod_paths.is_empty() && drv_graph_json.is_empty() {
            tracing::info!("Nothing to push for {input}");
            continue;
        }

        // 3. Check which FODs the server already has.
        let fod_hashes: Vec<String> = fod_paths
            .iter()
            .filter_map(|p| store::store_path_hash(p).map(String::from))
            .collect();

        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            let client = push_http_client()?;

            // Check which FODs are already on the server.
            let mut to_push = Vec::new();
            let mut already_present = 0u64;

            for (path, hash) in fod_paths.iter().zip(fod_hashes.iter()) {
                let check_url = format!("{base_url}/{hash}.narinfo");
                let resp = send_idempotent(|| client.head(&check_url)).await?;
                if resp.status().is_success() {
                    already_present += 1;
                } else {
                    to_push.push(path.clone());
                }
            }

            if already_present > 0 {
                tracing::info!("{already_present} FODs already on server");
            }

            if to_push.is_empty() {
                tracing::info!("All FODs already present, pushing derivation graph only");
            } else {
                tracing::info!("{} FODs to push", to_push.len());

                // Push FOD NARs.
                let bar = ekapkgs_ui::progress::item_bar(to_push.len() as u64, "sources");
                let results =
                    futures::stream::iter(to_push.iter())
                        .map(|path| {
                            let client = client.clone();
                            let base = base_url.to_owned();
                            let token = token.clone();
                            let path = path.clone();
                            async move {
                                push_single_path(&client, &base, token.as_deref(), &path).await
                            }
                        })
                        .buffer_unordered(PUSH_CONCURRENCY)
                        .collect::<Vec<_>>()
                        .await;

                for result in &results {
                    match result {
                        Ok(_) => bar.inc(1),
                        Err(e) => {
                            tracing::warn!("FOD push failed: {e:#}");
                            bar.inc(1);
                        },
                    }
                }
                bar.finish_and_clear();
            }

            // 4. Push the compressed derivation graph as a special object.
            let drv_url = format!("{base_url}/source-manifest");
            let mut req = client
                .put(&drv_url)
                .header("Content-Type", "application/zstd")
                .body(drv_graph_compressed);
            if let Some(t) = &token {
                req = req.header("Authorization", format!("Bearer {t}"));
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    tracing::info!("Derivation graph uploaded");
                },
                Ok(resp) => {
                    tracing::warn!(
                        "Derivation graph upload returned {}: server may not support source-only \
                         transfers yet",
                        resp.status()
                    );
                },
                Err(e) => {
                    tracing::warn!("Derivation graph upload failed: {e}");
                },
            }

            tracing::info!(
                "Source-only push complete for {input}: {} FODs transferred",
                to_push.len()
            );

            Ok::<(), color_eyre::Report>(())
        })?;
    }

    Ok(())
}

enum PushResult {
    Uploaded {
        /// Uncompressed NAR size (closure contribution).
        nar_size: u64,
        /// Bytes actually transferred (NAR dump size).
        upload_size: u64,
    },
    AlreadyExists,
}

async fn push_single_path(
    client: &reqwest::Client,
    base_url: &str,
    token: Option<&str>,
    store_path: &str,
) -> color_eyre::Result<PushResult> {
    let hash = store::store_path_hash(store_path)
        .ok_or_else(|| color_eyre::eyre::eyre!("invalid store path: {store_path}"))?;

    // Check if already on server.
    let check_url = format!("{base_url}/{hash}.narinfo");
    let resp = send_idempotent(|| client.head(&check_url)).await?;
    if resp.status().is_success() {
        return Ok(PushResult::AlreadyExists);
    }

    // Get path info.
    let path_info_output = NixCommand::new(&["path-info", "--json"])
        .arg(store_path)
        .output()?;
    let path_info_str = String::from_utf8_lossy(&path_info_output.stdout);

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PathInfo {
        nar_hash: String,
        nar_size: u64,
        #[serde(default)]
        references: Vec<String>,
        #[serde(default)]
        signatures: Vec<String>,
        ca: Option<String>,
    }

    let infos: std::collections::HashMap<String, PathInfo> = serde_json::from_str(&path_info_str)?;
    let (path, info) = infos
        .into_iter()
        .next()
        .ok_or_else(|| color_eyre::eyre::eyre!("no path info for {store_path}"))?;

    let nar_url = format!("nar/{hash}.nar");

    // Build narinfo.
    let refs: Vec<String> = info
        .references
        .iter()
        .map(|r| r.rsplit('/').next().unwrap_or(r).to_owned())
        .collect();

    let mut narinfo = String::new();
    narinfo.push_str(&format!("StorePath: {}\n", path));
    narinfo.push_str(&format!("URL: {nar_url}\n"));
    narinfo.push_str("Compression: none\n");
    narinfo.push_str(&format!("FileHash: {}\n", info.nar_hash));
    // Uncompressed upload: the file is the NAR itself.
    narinfo.push_str(&format!("FileSize: {}\n", info.nar_size));
    narinfo.push_str(&format!("NarHash: {}\n", info.nar_hash));
    narinfo.push_str(&format!("NarSize: {}\n", info.nar_size));
    if !refs.is_empty() {
        narinfo.push_str(&format!("References: {}\n", refs.join(" ")));
    }
    for sig in &info.signatures {
        narinfo.push_str(&format!("Sig: {sig}\n"));
    }
    if let Some(ca) = &info.ca {
        narinfo.push_str(&format!("CA: {ca}\n"));
    }

    let nar_upload_url = format!("{base_url}/{nar_url}");
    upload_nar(client, &nar_upload_url, token, store_path, info.nar_size).await?;

    let narinfo_url = format!("{base_url}/{hash}.narinfo");
    let resp = send_idempotent(|| {
        let req = client.put(&narinfo_url).body(narinfo.clone());
        match token {
            Some(t) => req.header("Authorization", format!("Bearer {t}")),
            None => req,
        }
    })
    .await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(color_eyre::eyre::eyre!(
            "narinfo upload failed: {status} {body}"
        ));
    }

    Ok(PushResult::Uploaded {
        nar_size: info.nar_size,
        upload_size: info.nar_size,
    })
}

/// Attempts for a NAR upload that fails in a way a retry can fix: no response
/// (connection refused, reset or timed out) or a busy/restarting server.
const NAR_UPLOAD_ATTEMPTS: u32 = 3;

/// Upload a store path's NAR, retrying failures a retry can fix.
async fn upload_nar(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    store_path: &str,
    nar_size: u64,
) -> color_eyre::Result<()> {
    let mut delay = std::time::Duration::from_secs(2);
    let mut attempt = 1;
    loop {
        match upload_nar_once(client, url, token, store_path, nar_size).await {
            Ok(()) => return Ok(()),
            Err(e) if attempt < NAR_UPLOAD_ATTEMPTS && e.is_retryable() => {
                tracing::warn!(
                    "NAR upload of {store_path} failed (attempt {attempt} of \
                     {NAR_UPLOAD_ATTEMPTS}), retrying in {delay:?}: {e}"
                );
                tokio::time::sleep(delay).await;
                delay *= 2;
                attempt += 1;
            },
            Err(e) => return Err(color_eyre::eyre::eyre!("NAR upload failed: {e}")),
        }
    }
}

/// Why one NAR upload attempt failed.
enum NarUploadError {
    /// No response: the connection was refused, reset or timed out.
    Request(reqwest::Error),
    /// The server answered with an error status.
    Status(reqwest::StatusCode, String),
    /// `nix-store --dump` failed on its own, not because the upload stopped
    /// reading its output.
    Dump(String),
    Other(color_eyre::Report),
}

impl NarUploadError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Request(e) => e.is_connect() || e.is_timeout() || e.is_request(),
            Self::Status(status, _) => is_retryable_status(*status),
            Self::Dump(_) | Self::Other(_) => false,
        }
    }
}

impl std::fmt::Display for NarUploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(e) => {
                f.write_str(&error_chain(e))?;
                if has_timed_out_io_error(e) {
                    write!(
                        f,
                        " (the server stopped reading the upload for {}s or stopped answering; \
                         its log says which upload it was working on)",
                        UPLOAD_STALL_TIMEOUT.as_secs()
                    )?;
                }
                Ok(())
            },
            Self::Status(status, body) if body.is_empty() => write!(f, "server replied {status}"),
            Self::Status(status, body) => write!(f, "server replied {status}: {body}"),
            Self::Dump(msg) => f.write_str(msg),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

/// An error and its sources, joined with ": ".
fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let msg = s.to_string();
        if !out.ends_with(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        source = s.source();
    }
    out
}

/// Whether the connection failed with ETIMEDOUT: the kernel gave up on it
/// (`TCP_USER_TIMEOUT` or retransmissions), as opposed to a request timeout.
fn has_timed_out_io_error(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = Some(e);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::TimedOut {
                return true;
            }
        }
        source = s.source();
    }
    false
}

/// One attempt at streaming a NAR from `nix-store --dump` to the server.
async fn upload_nar_once(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    store_path: &str,
    nar_size: u64,
) -> Result<(), NarUploadError> {
    use tokio::io::AsyncReadExt;

    // Stream the NAR straight from `nix-store --dump` to the server. Buffering
    // it held a full copy of every in-flight NAR in memory, which for large
    // outputs pushed the client to many GiB per process.
    let mut dump = tokio::process::Command::new("nix-store")
        .arg("--dump")
        .arg(store_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| NarUploadError::Other(e.into()))?;
    let (Some(stdout), Some(mut stderr)) = (dump.stdout.take(), dump.stderr.take()) else {
        return Err(NarUploadError::Other(color_eyre::eyre::eyre!(
            "nix-store --dump has no stdout or stderr"
        )));
    };
    // Read stderr alongside the upload so nix-store can't block on it.
    let stderr = tokio::spawn(async move {
        let mut out = String::new();
        let _ = stderr.read_to_string(&mut out).await;
        out
    });

    let mut req = client
        .put(url)
        // A dump that ends early no longer matches this length, so the
        // request fails instead of uploading a truncated NAR.
        .header(reqwest::header::CONTENT_LENGTH, nar_size)
        .body(reqwest::Body::wrap_stream(read_chunks(stdout)));
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let sent = req.send().await;
    let dump_status = dump
        .wait()
        .await
        .map_err(|e| NarUploadError::Other(e.into()))?;
    let dump_stderr = stderr.await.unwrap_or_default();
    let dump_error = (!dump_status.success()).then(|| {
        let msg = dump_stderr.trim();
        if msg.is_empty() {
            format!("nix-store --dump failed for {store_path}: {dump_status}")
        } else {
            format!("nix-store --dump failed for {store_path}: {dump_status}: {msg}")
        }
    });
    // When the upload fails, the request stops reading the dump and
    // nix-store dies of a broken pipe. The upload's error is the cause then.
    let dump_broke_pipe = dump_stderr.contains("Broken pipe");

    match sent {
        Err(e) => match dump_error {
            Some(msg) if !dump_broke_pipe => Err(NarUploadError::Dump(msg)),
            _ => Err(NarUploadError::Request(e)),
        },
        Ok(resp) if !resp.status().is_success() => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            Err(NarUploadError::Status(status, body.trim().to_owned()))
        },
        Ok(_) => dump_error.map_or(Ok(()), |msg| Err(NarUploadError::Dump(msg))),
    }
}

/// Responses a retry can fix: the server timed out, is overloaded, or is
/// restarting.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 502 | 503 | 504)
}

/// Read `r` to EOF as a stream of buffers, for use as a streaming request body.
fn read_chunks<R>(r: R) -> impl futures::Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    const READ_BUF: usize = 256 * 1024;
    futures::stream::try_unfold(r, |mut r| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; READ_BUF];
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((buf, r)))
    })
}

/// How long to wait for a TCP connection to the cache. An overloaded or
/// restarting server can leave connects hanging for the kernel's full SYN
/// retry budget (about two minutes); fail fast and retry instead.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Overall timeout for small metadata requests (narinfo HEAD and PUT).
const METADATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Attempts for idempotent metadata requests that fail to connect or time out.
const METADATA_ATTEMPTS: u32 = 4;

/// Paths uploaded concurrently by one push. Matches the server's NAR ingest
/// limit; more only queues on the server while it holds request bodies.
const PUSH_CONCURRENCY: usize = 4;

/// How long the server may leave an upload unread before the kernel drops
/// the connection (`TCP_USER_TIMEOUT`). reqwest sets 30s by default, which
/// aborted uploads queued on the server behind other ingests: a server that
/// isn't reading an upload yet looks like a dead peer to a short user
/// timeout. Kept finite so a wedged server can't hang a push forever.
const UPLOAD_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// HTTP client for pushing to a cache.
fn push_http_client() -> color_eyre::Result<reqwest::Client> {
    let builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
    // reqwest only sets a TCP user timeout on these platforms.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(UPLOAD_STALL_TIMEOUT);
    Ok(builder.build()?)
}

/// Send an idempotent request, retrying with backoff when it fails to
/// connect, times out, or gets a response a retry can fix (408, 429, 502,
/// 503, 504). `build` is called once per attempt.
async fn send_idempotent(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let mut delay = std::time::Duration::from_secs(1);
    let mut attempt = 1;
    loop {
        let result = build().timeout(METADATA_TIMEOUT).send().await;
        let retry = attempt < METADATA_ATTEMPTS
            && match &result {
                Err(e) => e.is_connect() || e.is_timeout(),
                Ok(resp) => is_retryable_status(resp.status()),
            };
        if !retry {
            return result;
        }
        match &result {
            Err(e) => tracing::debug!("attempt {attempt} failed, retrying in {delay:?}: {e}"),
            Ok(resp) => tracing::debug!(
                "attempt {attempt} got {}, retrying in {delay:?}",
                resp.status()
            ),
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
        attempt += 1;
    }
}

/// Returns `(top_level_paths, all_closure_paths)`.
///
/// `top_level_paths` are the direct inputs (or build outputs) before closure
/// expansion — these are the paths the user actually asked to push and should
/// be used for display purposes.  `all_closure_paths` is the deduplicated full
/// closure that must actually be uploaded.
fn resolve_store_paths(
    inputs: &[String],
) -> color_eyre::Result<(HashSet<String>, HashSet<String>)> {
    let mut top_level = HashSet::new();
    let mut paths = HashSet::new();

    for input in inputs {
        if input.starts_with("/nix/store/") {
            top_level.insert(input.clone());

            let output = NixCommand::new(&["path-info", "--recursive", "--json"])
                .arg(input)
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);

            let entries: HashMap<String, serde_json::Value> = serde_json::from_str(&stdout)?;
            paths.extend(entries.into_keys());
        } else {
            tracing::info!("Building {input}...");
            let build_output = NixCommand::new(&["build"])
                .arg(input)
                .arg("--json")
                .output()?;
            let stdout = String::from_utf8_lossy(&build_output.stdout);

            let outputs: Vec<ekapkgs_nix::eval::BuildOutput> = serde_json::from_str(&stdout)?;

            for build in &outputs {
                for out_path in build.paths().map(str::to_owned) {
                    let closure_output = NixCommand::new(&["path-info", "--recursive", "--json"])
                        .arg(&out_path)
                        .output()?;
                    let closure_str = String::from_utf8_lossy(&closure_output.stdout);

                    let entries: HashMap<String, serde_json::Value> =
                        serde_json::from_str(&closure_str)?;
                    paths.extend(entries.into_keys());

                    top_level.insert(out_path);
                }
            }
        }
    }

    Ok((top_level, paths))
}

// --- pull ---

fn cmd_pull(paths: &[String], cache_name: Option<&str>) -> color_eyre::Result<()> {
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

    // A valid path's closure is always valid, so only missing outputs need
    // their closure resolved.
    let (local_outputs, missing_outputs) = store::partition_local(&outputs)?;

    if missing_outputs.is_empty() {
        tracing::info!("All {} paths already in local store", local_outputs.len());
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let spinner = ekapkgs_ui::progress::spinner("Resolving runtime closure...");

        let closure = crate::negotiate::negotiate_closure(
            &server_url,
            store_path_hashes(&missing_outputs),
            Vec::new(),
        )
        .await?;
        let closure_paths = runtime_closure_paths(&missing_outputs, &closure.available);

        let (have, want) = store::partition_local(&closure_paths)?;

        spinner.finish_and_clear();

        tracing::info!(
            "{} paths to fetch ({} already local)",
            want.len(),
            have.len()
        );

        let want_hashes = store_path_hashes(&want);
        let have_hashes = store_path_hashes(&have);

        let spinner = ekapkgs_ui::progress::spinner("Negotiating with cache...");

        let response =
            crate::negotiate::negotiate(&server_url, want_hashes.clone(), have_hashes.clone())
                .await?;

        spinner.finish_and_clear();

        let avail = response.available.len();
        let unavail = response.unavailable.len();

        if avail > 0 {
            tracing::info!("{avail} paths available from cache");

            let mut imported = false;

            // Tier 1: CAS chunk-based pull (if server has CAS data).
            if !response.ca_path_mappings.is_empty() {
                match crate::cas_pull::cas_pull(
                    &server_url,
                    want_hashes.clone(),
                    have_hashes.clone(),
                    &response.available,
                    config.defaults.max_parallel_downloads,
                )
                .await
                {
                    Ok(true) => {
                        tracing::info!("Imported {avail} paths (CAS)");
                        imported = true;
                    },
                    Ok(false) => {
                        tracing::debug!("CAS pull not available, falling back");
                    },
                    Err(e) => {
                        tracing::warn!("CAS pull failed: {e}, falling back");
                    },
                }
            }

            // Tier 2: gRPC streaming.
            if !imported {
                match crate::download::stream_and_import(&server_url, &response).await {
                    Ok(()) => {
                        tracing::info!("Imported {avail} paths (streamed)");
                        imported = true;
                    },
                    Err(e) => {
                        let is_unimplemented = e
                            .downcast_ref::<tonic::Status>()
                            .is_some_and(|s| s.code() == tonic::Code::Unimplemented);

                        if is_unimplemented {
                            tracing::info!(
                                "Server does not support streaming, using HTTP downloads"
                            );
                        } else {
                            return Err(e);
                        }
                    },
                }
            }

            // Tier 3: HTTP batch download.
            if !imported {
                crate::download::download_and_import(
                    &server_url,
                    &response,
                    config.defaults.max_parallel_downloads,
                )
                .await?;
                tracing::info!("Imported {avail} paths");
            }
        }

        if unavail > 0 {
            tracing::warn!("{unavail} paths not available on cache");
        }

        Ok::<(), color_eyre::Report>(())
    })?;

    Ok(())
}

// --- warm ---

fn cmd_warm(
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

    // Partition diff paths into local and remote.
    let (have, want) = store::partition_local(
        &diff_paths
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>(),
    )?;

    if want.is_empty() {
        tracing::info!("All {} diff paths already in local store", have.len());
        return Ok(());
    }

    tracing::info!(
        "{} paths to warm ({} already local)",
        want.len(),
        have.len()
    );

    let want_hashes: Vec<String> = want
        .iter()
        .filter_map(|p| store::store_path_hash(p).map(String::from))
        .collect();
    let have_hashes: Vec<String> = have
        .iter()
        .filter_map(|p| store::store_path_hash(p).map(String::from))
        .collect();

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let spinner = ekapkgs_ui::progress::spinner("Negotiating with cache...");

        let response =
            crate::negotiate::negotiate(&server_url, want_hashes.clone(), have_hashes.clone())
                .await?;

        spinner.finish_and_clear();

        let avail = response.available.len();
        let unavail = response.unavailable.len();

        if avail > 0 {
            tracing::info!("{avail} paths available from cache");

            let mut imported = false;

            // Tier 1: CAS chunk-based pull.
            if !response.ca_path_mappings.is_empty() {
                match crate::cas_pull::cas_pull(
                    &server_url,
                    want_hashes,
                    have_hashes,
                    &response.available,
                    config.defaults.max_parallel_downloads,
                )
                .await
                {
                    Ok(true) => {
                        tracing::info!("Warmed {avail} paths (CAS)");
                        imported = true;
                    },
                    Ok(false) => {},
                    Err(e) => {
                        tracing::warn!("CAS warm failed: {e}, falling back");
                    },
                }
            }

            // Tier 2: gRPC streaming.
            if !imported {
                match crate::download::stream_and_import(&server_url, &response).await {
                    Ok(()) => {
                        tracing::info!("Warmed {avail} paths (streamed)");
                        imported = true;
                    },
                    Err(e) => {
                        let is_unimplemented = e
                            .downcast_ref::<tonic::Status>()
                            .is_some_and(|s| s.code() == tonic::Code::Unimplemented);
                        if !is_unimplemented {
                            return Err(e);
                        }
                    },
                }
            }

            // Tier 3: HTTP batch download.
            if !imported {
                crate::download::download_and_import(
                    &server_url,
                    &response,
                    config.defaults.max_parallel_downloads,
                )
                .await?;
                tracing::info!("Warmed {avail} paths");
            }
        }

        if unavail > 0 {
            tracing::warn!("{unavail} paths not available on cache");
        }

        Ok::<(), color_eyre::Report>(())
    })?;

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

// --- cache management ---

fn cmd_add(name: &str, url: &str) -> color_eyre::Result<()> {
    let mut config = ClientConfig::load()?;

    if config.resolve_cache(name).is_some() {
        return Err(color_eyre::eyre::eyre!("cache {name:?} already exists"));
    }

    let base = url.trim_end_matches('/');

    // Try to discover the public signing key from the server.
    let trusted_key = match fetch_public_key(base) {
        Ok(key) => {
            tracing::info!("Discovered public key: {key}");
            Some(key)
        },
        Err(e) => {
            tracing::debug!("Could not discover public key: {e}");
            None
        },
    };

    config.caches.push(crate::config::CacheConfig {
        name: name.to_owned(),
        url: base.to_owned(),
        trusted_key,
        trust_root: None,
        token: None,
        priority: 10,
        protocol: crate::config::CacheProtocol::Auto,
    });

    config.save()?;
    tracing::info!("Cache {name:?} added ({base})");
    Ok(())
}

/// Fetch the public signing key from a cache server's API.
fn fetch_public_key(base_url: &str) -> color_eyre::Result<String> {
    let url = format!("{base_url}/api/v1/cache-info");
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let resp = reqwest::Client::new().get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(color_eyre::eyre::eyre!(
                "cache-info returned {}",
                resp.status()
            ));
        }
        let body: serde_json::Value = resp.json().await?;
        body.get("public_key")
            .and_then(|k| k.as_str())
            .map(str::to_owned)
            .ok_or_else(|| color_eyre::eyre::eyre!("no public_key in response"))
    })
}

fn cmd_remove(name: &str) -> color_eyre::Result<()> {
    let mut config = ClientConfig::load()?;
    let before = config.caches.len();
    config.caches.retain(|c| c.name != name);
    if config.caches.len() == before {
        tracing::info!("No cache found for {name:?}");
    } else {
        config.save()?;
        tracing::info!("Cache {name:?} removed");
    }
    Ok(())
}

fn cmd_list() -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    if config.caches.is_empty() {
        tracing::info!("No caches configured");
        return Ok(());
    }

    for cache in &config.caches {
        let auth_status = if cache.token.is_some() {
            "authenticated"
        } else {
            "no token"
        };
        let protocol = format!("{:?}", cache.protocol).to_lowercase();
        tracing::info!(
            "{} → {} (priority={}, protocol={}, {})",
            cache.name,
            cache.url,
            cache.priority,
            protocol,
            auth_status,
        );
    }

    Ok(())
}

// --- auth ---

fn cmd_auth(command: AuthCommand) -> color_eyre::Result<()> {
    match command {
        AuthCommand::Login { cache, token } => {
            let mut config = ClientConfig::load()?;
            let entry = config.resolve_cache_mut(&cache).ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "cache {cache:?} not found — add it with: ekapkgs cache add {cache} <url>"
                )
            })?;
            entry.token = Some(token);
            config.save()?;
            tracing::info!("Token saved for {cache}");
            Ok(())
        },

        AuthCommand::Logout { cache } => {
            let mut config = ClientConfig::load()?;
            if let Some(entry) = config.resolve_cache_mut(&cache) {
                entry.token = None;
                config.save()?;
                tracing::info!("Token removed for {cache}");
            } else {
                tracing::info!("No cache found for {cache:?}");
            }
            Ok(())
        },

        AuthCommand::Status => cmd_list(),

        AuthCommand::Token {
            cache,
            admin_token,
            name,
        } => {
            let config = ClientConfig::load()?;
            let cache_entry = require_cache(&config, &cache)?;
            let cache_url = cache_entry.url.clone();

            let name = name.unwrap_or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unnamed".to_owned())
            });

            let rt = tokio::runtime::Runtime::new()?;
            let token_value =
                rt.block_on(async { mint_token_http(&cache_url, &admin_token, &name).await })?;

            let mut config = ClientConfig::load()?;
            let entry = config
                .resolve_cache_mut(&cache)
                .ok_or_else(|| color_eyre::eyre::eyre!("cache {cache:?} not found"))?;
            entry.token = Some(token_value.clone());
            config.save()?;
            tracing::info!("Token minted and saved for {cache}");
            Ok(())
        },
    }
}

async fn mint_token_http(
    cache_url: &str,
    admin_token: &str,
    name: &str,
) -> color_eyre::Result<String> {
    let url = format!("{}/api/v1/tokens", cache_url.trim_end_matches('/'));
    let body = serde_json::json!({ "name": name });

    let resp = reqwest::Client::new()
        .post(&url)
        .header("Authorization", format!("Bearer {admin_token}"))
        .json(&body)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(color_eyre::eyre::eyre!("server error: {status} {text}"));
    }

    let parsed: serde_json::Value = resp.json().await?;
    parsed
        .get("token")
        .and_then(|t| t.as_str())
        .map(str::to_owned)
        .ok_or_else(|| color_eyre::eyre::eyre!("no token in server response"))
}
