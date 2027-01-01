use super::resolve_cache_for_action;
use crate::config::ClientConfig;

// --- status ---

pub(super) fn cmd_status(cache_name: Option<&str>) -> color_eyre::Result<()> {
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

pub(super) fn cmd_history(
    output: &std::path::Path,
    cache_name: Option<&str>,
) -> color_eyre::Result<()> {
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
