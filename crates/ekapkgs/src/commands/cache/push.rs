use std::collections::HashMap;

use ekapkgs_nix::installable::Installable;
use ekapkgs_nix::{NixCommand, eval, store};
use futures::StreamExt;

use super::{resolve_cache_for_action, warn_insecure_token};
use crate::config::ClientConfig;

// --- push ---

pub(super) fn cmd_push(paths: &[String], cache_name: Option<&str>) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let (server_url, token) = resolve_cache_for_action(&config, cache_name)?;
    let base_url = server_url.trim_end_matches('/');
    warn_insecure_token(base_url, token.as_deref());

    let mut sorted_top = resolve_store_paths(paths)?;
    sorted_top.sort();
    sorted_top.dedup();

    // One `nix path-info` for the whole closure: the paths to upload, their
    // sizes, and the metadata each narinfo needs.
    let infos = if sorted_top.is_empty() {
        HashMap::new()
    } else {
        store::path_info(&sorted_top, &["--recursive"])?
    };

    if infos.is_empty() {
        tracing::info!("Nothing to push");
        return Ok(());
    }

    let total_closure_size: u64 = infos.values().map(|i| i.nar_size).sum();
    let nar_size = |path: &str| infos.get(path).map_or(0, |i| i.nar_size);

    // Pre-push summary: list every top-level output with its individual size,
    // then a closure total.
    let mut top_level_total = 0u64;

    tracing::info!("Pushing to {base_url}:");
    for tl in &sorted_top {
        let (name, ver) = store::parse_store_path_name(tl);
        let pkg_name = if ver.is_empty() {
            name.to_owned()
        } else {
            format!("{name}-{ver}")
        };
        let size = nar_size(tl);
        top_level_total += size;
        tracing::info!("  {pkg_name} ({})", ekapkgs_ui::format::format_bytes(size),);
    }

    let n_outputs = sorted_top.len();
    let n_paths = infos.len();
    let suffix = if n_outputs == 1 { "" } else { "s" };
    tracing::info!(
        "{} in {n_outputs} output{suffix}, {} closure ({n_paths} paths)",
        ekapkgs_ui::format::format_bytes(top_level_total),
        ekapkgs_ui::format::format_bytes(total_closure_size),
    );

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let client = push_http_client()?;
        let bar = ekapkgs_ui::progress::item_bar(n_paths as u64, "paths");

        let results = futures::stream::iter(infos.iter())
            .map(|(path, info)| {
                push_single_path(&client, base_url, token.as_deref(), path, Some(info))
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

// --- push --sources-only ---

pub(super) fn cmd_push_sources(
    paths: &[String],
    cache_name: Option<&str>,
) -> color_eyre::Result<()> {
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

        // 2. Identify FOD (fixed-output derivation) paths from the same graph.
        let fod_paths = if drv_graph_json.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice::<eval::DerivationShowOutput>(&drv_graph_json)?.fod_paths()
        };
        tracing::info!(
            "Found {} fixed-output derivations (sources)",
            fod_paths.len()
        );

        if fod_paths.is_empty() && drv_graph_json.is_empty() {
            tracing::info!("Nothing to push for {input}");
            continue;
        }

        // Sources that aren't valid locally are left out; pushing them
        // fails unless the server already has them.
        let infos = if fod_paths.is_empty() {
            HashMap::new()
        } else {
            store::path_info(&fod_paths, &[])?
        };

        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            let client = push_http_client()?;

            // 3. Push the FODs the server lacks; each push checks first.
            let bar = ekapkgs_ui::progress::item_bar(fod_paths.len() as u64, "sources");
            let results = futures::stream::iter(fod_paths.iter())
                .map(|path| {
                    push_single_path(&client, base_url, token.as_deref(), path, infos.get(path))
                })
                .buffer_unordered(PUSH_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;
            bar.finish_and_clear();

            let mut already_present = 0u64;
            let mut transferred = 0u64;
            for result in &results {
                match result {
                    Ok(PushResult::AlreadyExists) => already_present += 1,
                    Ok(PushResult::Uploaded { .. }) => transferred += 1,
                    Err(e) => tracing::warn!("FOD push failed: {e:#}"),
                }
            }

            if already_present > 0 {
                tracing::info!("{already_present} FODs already on server");
            }
            if already_present as usize == fod_paths.len() {
                tracing::info!("All FODs already present, pushing derivation graph only");
            }

            // 4. Push the compressed derivation graph as a special object.
            let drv_url = format!("{base_url}/source-manifest");
            let mut req = client
                .put(&drv_url)
                .header("Content-Type", "application/zstd")
                .body(drv_graph_compressed);
            if let Some(t) = &token {
                req = req.bearer_auth(t);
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

            tracing::info!("Source-only push complete for {input}: {transferred} FODs transferred");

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
    info: Option<&store::PathInfo>,
) -> color_eyre::Result<PushResult> {
    let hash = store::store_path_hash(store_path)
        .ok_or_else(|| color_eyre::eyre::eyre!("invalid store path: {store_path}"))?;

    // Check if already on server.
    let check_url = format!("{base_url}/{hash}.narinfo");
    let resp = send_idempotent(|| client.head(&check_url)).await?;
    if resp.status().is_success() {
        return Ok(PushResult::AlreadyExists);
    }

    let info = info.ok_or_else(|| color_eyre::eyre::eyre!("no path info for {store_path}"))?;

    let nar_url = format!("nar/{hash}.nar");
    let narinfo = push_narinfo_text(store_path, &nar_url, info);

    let nar_upload_url = format!("{base_url}/{nar_url}");
    upload_nar(client, &nar_upload_url, token, store_path, info.nar_size).await?;

    let narinfo_url = format!("{base_url}/{hash}.narinfo");
    let resp = send_idempotent(|| {
        let req = client.put(&narinfo_url).body(narinfo.clone());
        match token {
            Some(t) => req.bearer_auth(t),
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

/// The narinfo for an uncompressed NAR upload: the file is the NAR itself.
fn push_narinfo_text(store_path: &str, nar_url: &str, info: &store::PathInfo) -> String {
    crate::download::narinfo_text(&crate::download::NarinfoFields {
        store_path,
        url: nar_url,
        compression: "none",
        file_hash: &info.nar_hash,
        file_size: info.nar_size,
        nar_hash: &info.nar_hash,
        nar_size: info.nar_size,
        references: &info.references,
        signatures: &info.signatures,
        ca: info.ca.as_deref().unwrap_or_default(),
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
        req = req.bearer_auth(t);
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

/// The top-level store paths to push: store path inputs as given, other
/// installables built and replaced by their outputs.
///
/// These are the paths the user actually asked to push, for display; their
/// closures are what gets uploaded.
fn resolve_store_paths(inputs: &[String]) -> color_eyre::Result<Vec<String>> {
    let mut top_level = Vec::new();

    for input in inputs {
        if input.starts_with("/nix/store/") {
            top_level.push(input.clone());
        } else {
            tracing::info!("Building {input}...");
            let outputs: Vec<eval::BuildOutput> = NixCommand::new(&["build"])
                .arg(input)
                .arg("--json")
                .json()?;
            top_level.extend(
                outputs
                    .iter()
                    .flat_map(eval::BuildOutput::paths)
                    .map(str::to_owned),
            );
        }
    }

    Ok(top_level)
}
