use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::AppState;
use crate::storage::ChannelWriter;

/// GET /health
pub async fn health() -> impl IntoResponse {
    (StatusCode::OK, "OK\n")
}

/// GET /version
pub async fn version() -> impl IntoResponse {
    let body = format!("{} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    (StatusCode::OK, body)
}

/// GET /api/v1/cache-info — machine-readable cache metadata including public key.
pub async fn cache_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let body = serde_json::json!({
        "public_key": state.signer.public_key(),
        "priority": state.priority,
        "store_dir": state.store_dir,
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
}

/// POST /api/v1/tokens — mint a new push token (requires admin token).
pub async fn create_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(admin_token) = &state.admin_token else {
        return (StatusCode::FORBIDDEN, "token minting not configured").into_response();
    };

    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    match auth {
        Some(token) if token == admin_token => {},
        _ => {
            return (StatusCode::UNAUTHORIZED, "invalid or missing admin token").into_response();
        },
    }

    #[derive(Deserialize)]
    struct MintRequest {
        name: Option<String>,
    }

    let req: MintRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
        },
    };

    let name = req.name.unwrap_or_else(|| "unnamed".to_owned());

    let result = (|| -> color_eyre::Result<String> {
        let mut store = crate::tokens::TokenStore::load(&state.token_store_path)?;
        let token_value = store.create(
            &name,
            crate::tokens::Permissions {
                read: true,
                write: true,
            },
        )?;
        store.save(&state.token_store_path)?;
        Ok(token_value)
    })();

    match result {
        Ok(token_value) => {
            // Update in-memory tokens.
            {
                let mut tokens = state.write_tokens.write().await;
                tokens.push(token_value.clone());
            }
            let body = serde_json::json!({
                "token": token_value,
                "name": name,
            });
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body.to_string(),
            )
                .into_response()
        },
        Err(e) => {
            tracing::error!("Failed to mint token: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to mint token: {e}"),
            )
                .into_response()
        },
    }
}

/// GET /nix-cache-info
pub async fn nix_cache_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let body = format!(
        "StoreDir: {}\nWantMassQuery: 1\nPriority: {}\n",
        state.store_dir, state.priority
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/x-nix-cache-info")],
        body,
    )
}

/// GET /ekapkgs-cache-info — plain-text cache status including storage stats and dedup info.
pub async fn ekapkgs_cache_info(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    use crate::gc::format_bytes;

    let storage = &state.storage;
    let mut lines = Vec::new();

    if storage.supports_cas() {
        lines.push("Backend: castore".to_owned());
        if let Some(cas) = storage
            .as_any()
            .downcast_ref::<crate::storage::castore::CastoreBackend>()
        {
            let s = cas.cache_stats();

            lines.push(format!("StorePaths: {}", s.paths));
            lines.push(format!("TotalNarSize: {}", format_bytes(s.nar_size)));
            lines.push(format!("Chunks: {}", s.chunks));
            lines.push(format!("ChunkBytes: {}", format_bytes(s.chunk_bytes)));
            lines.push(format!("UniqueFiles: {}", s.unique_files));
            lines.push(format!("FileChunkRefs: {}", s.file_chunk_refs));
            lines.push(format!("DiskBytes: {}", format_bytes(s.disk_bytes)));
            lines.push(format!("InlineChunks: {}", s.inline_chunks));
            lines.push(format!("CompressedChunks: {}", s.compressed_chunks));

            if s.nar_size > 0 {
                let saved = s.nar_size.saturating_sub(s.chunk_bytes);
                let ratio = (saved as f64 / s.nar_size as f64) * 100.0;
                lines.push(format!("DedupSaved: {} ({ratio:.1}%)", format_bytes(saved)));
            }
            if s.chunk_bytes > 0 && s.disk_bytes < s.chunk_bytes {
                let saved = s.chunk_bytes - s.disk_bytes;
                let ratio = (saved as f64 / s.chunk_bytes as f64) * 100.0;
                lines.push(format!(
                    "CompressionSaved: {} ({ratio:.1}%)",
                    format_bytes(saved)
                ));
            }
        }
    } else if storage
        .as_any()
        .downcast_ref::<crate::storage::nix_store::NixStoreBackend>()
        .is_some()
    {
        lines.push("Backend: nix-store".to_owned());
    } else {
        lines.push("Backend: filesystem".to_owned());
    }

    let metrics = &state.metrics;
    let gc_runs = metrics.gc_runs_total.get();
    let gc_evicted = metrics.gc_paths_evicted_total.get();
    let gc_freed = metrics.gc_bytes_freed_total.get();
    lines.push(format!("GCRuns: {gc_runs}"));
    lines.push(format!("GCPathsEvicted: {gc_evicted}"));
    lines.push(format!("GCBytesFreed: {}", format_bytes(gc_freed)));

    let body = lines.join("\n") + "\n";
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/x-ekapkgs-cache-info")],
        body,
    )
}

/// GET / — Root landing page with cache info, public keys, and nix.conf snippets.
pub async fn root(State(state): State<Arc<AppState>>, headers: HeaderMap) -> impl IntoResponse {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");

    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");

    let url = format!("{scheme}://{}", html_escape(host));
    let public_key = state.signer.public_key();

    let mut vars = std::collections::HashMap::new();
    vars.insert("url", url.as_str());
    vars.insert("public_key", public_key.as_str());
    vars.insert("key_name", state.signer.key_name());

    let body = render_template(ROOT_TEMPLATE_WITH_KEY, &vars);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
}

/// Single-pass `[[key]]` template renderer.
///
/// Inserted values are HTML-escaped. Unknown keys are left as `[[key]]`.
/// Values are never re-scanned (prevents injection).
fn render_template(template: &str, vars: &std::collections::HashMap<&str, &str>) -> String {
    let mut result = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find("[[") {
        result.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("]]") {
            let key = &after_open[..end];
            if let Some(value) = vars.get(key) {
                result.push_str(value);
            } else {
                // Unknown key — leave as-is.
                result.push_str("[[");
                result.push_str(key);
                result.push_str("]]");
            }
            rest = &after_open[end + 2..];
        } else {
            // No closing brackets — emit literally.
            result.push_str("[[");
            rest = after_open;
        }
    }
    result.push_str(rest);
    result
}

/// HTML-escape a string to prevent XSS.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

const ROOT_TEMPLATE_WITH_KEY: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Nix Binary Cache</title>
<style>
body { font-family: system-ui, sans-serif; max-width: 700px; margin: 2em auto; padding: 0 1em; color: #333; }
h1 { font-size: 1.4em; }
pre { background: #f4f4f4; padding: 1em; border-radius: 4px; overflow-x: auto; }
code { font-size: 0.9em; }
</style>
</head>
<body>
<h1>Nix Binary Cache</h1>
<p>This server provides a <a href="/nix-cache-info">Nix binary cache</a>.</p>

<h2>Public Key</h2>
<pre><code>[[public_key]]</code></pre>

<h2>Usage</h2>
<p>Add to <code>/etc/nix/nix.conf</code>:</p>
<pre><code>extra-substituters = [[url]]
extra-trusted-public-keys = [[public_key]]</code></pre>

<p>Or use with a single command:</p>
<pre><code>nix build --extra-substituters '[[url]]' --extra-trusted-public-keys '[[public_key]]' ...</code></pre>
</body>
</html>
"#;

/// Nix base32 alphabet: `0123456789abcdfghijklmnpqrsvwxyz` (no e, o, t, u).
/// Store path hashes are exactly 32 characters in this alphabet.
pub(crate) fn is_valid_store_hash(s: &str) -> bool {
    const NIX_BASE32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    s.len() == 32 && s.bytes().all(|b| NIX_BASE32.contains(&b))
}

/// Loose hash validation for non-store-path contexts (NAR filenames, etc.).
fn is_valid_nix_hash(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Query parameters for narinfo endpoint.
#[derive(Deserialize)]
pub struct NarInfoQuery {
    /// When present (any value), return JSON v3 format.
    json: Option<String>,
}

/// Validate that a NAR filename is safe: `{hash}.nar` or `{hash}.nar.{compression}`.
fn is_valid_nar_filename(s: &str) -> bool {
    if s.contains('/') || s.contains('\\') || s.contains("..") {
        return false;
    }

    let hash = if let Some(h) = s.strip_suffix(".nar.xz") {
        h
    } else if let Some(h) = s.strip_suffix(".nar.zst") {
        h
    } else if let Some(h) = s.strip_suffix(".nar") {
        h
    } else {
        return false;
    };

    is_valid_nix_hash(hash)
}

/// GET /{hash}.narinfo or GET /{hash}.ls
///
/// Supports `?json` query parameter to return NarInfo JSON v3 format.
/// Dispatches to the listing handler for `.ls` suffix.
pub async fn get_narinfo(
    State(state): State<Arc<AppState>>,
    Path(hash_narinfo): Path<String>,
    Query(query): Query<NarInfoQuery>,
) -> Response {
    // Dispatch .ls requests to the listing handler.
    if let Some(hash) = hash_narinfo.strip_suffix(".ls") {
        return super::listing::get_listing_inner(&state, hash).await;
    }

    // Strip the .narinfo suffix.
    let hash = hash_narinfo
        .strip_suffix(".narinfo")
        .unwrap_or(&hash_narinfo);

    if !is_valid_store_hash(hash) {
        return not_found_response();
    }

    state
        .metrics
        .narinfo_requests_total
        .with_label_values(&["attempt"])
        .inc();

    // Fast path: serve from narinfo text cache (skips DB + signing).
    if query.json.is_none() {
        if let Some(cached_text) = state.narinfo_cache.get(hash) {
            if let Some(ref tracker) = state.gc_tracker {
                tracker.record_access(hash);
            }
            state
                .metrics
                .narinfo_requests_total
                .with_label_values(&["hit"])
                .inc();
            let nar_link = cached_text
                .lines()
                .find_map(|l| l.strip_prefix("URL: "))
                .unwrap_or("")
                .to_owned();
            return (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/x-nix-narinfo".to_owned()),
                    (header::CACHE_CONTROL, "max-age=86400".to_owned()),
                    (HeaderName::from_static("nix-link"), nar_link),
                ],
                cached_text.to_string(),
            )
                .into_response();
        }
    }

    // Storage lookups hit SQLite and may block on disk; keep them off the
    // async workers so a slow lookup never stalls connection handling.
    let st = Arc::clone(&state);
    let hash_owned = hash.to_owned();
    let lookup = tokio::task::spawn_blocking(move || st.storage.get_narinfo(&hash_owned))
        .await
        .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));
    let narinfo = match lookup {
        Ok(Some(mut ni)) => {
            // Re-sign with our key if the narinfo doesn't already have our sig.
            let fingerprint = crate::signing::NarInfoSigner::fingerprint(
                &ni.store_path,
                &ni.nar_hash,
                ni.nar_size,
                &ni.references,
            );
            state
                .signer
                .apply_signature(&mut ni.signatures, &fingerprint);
            ni
        },
        Ok(None) => {
            state
                .metrics
                .narinfo_requests_total
                .with_label_values(&["miss"])
                .inc();
            return not_found_response();
        },
        Err(e) => {
            tracing::error!("narinfo lookup failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        },
    };

    // Record access for GC tracking.
    if let Some(ref tracker) = state.gc_tracker {
        tracker.record_access(hash);
    }

    state
        .metrics
        .narinfo_requests_total
        .with_label_values(&["hit"])
        .inc();

    // JSON v3 format requested via ?json query parameter.
    if query.json.is_some() {
        let json = narinfo_to_json(&narinfo, &state.store_dir);
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json".to_owned()),
                (header::CACHE_CONTROL, "max-age=86400".to_owned()),
            ],
            json,
        )
            .into_response();
    }

    let nar_link = &narinfo.url;
    let body = narinfo.to_narinfo_string();

    // Cache the signed narinfo text for future requests.
    let body_arc: std::sync::Arc<str> = body.clone().into();
    state.narinfo_cache.insert(hash.to_owned(), body_arc);

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/x-nix-narinfo".to_owned()),
            (header::CACHE_CONTROL, "max-age=86400".to_owned()),
            (HeaderName::from_static("nix-link"), nar_link.to_owned()),
        ],
        body,
    )
        .into_response()
}

/// Serialize a NarInfo to JSON v3 format.
fn narinfo_to_json(ni: &crate::storage::NarInfo, store_dir: &str) -> String {
    let references: Vec<&str> = ni
        .references
        .iter()
        .map(|r| r.rsplit('/').next().unwrap_or(r.as_str()))
        .collect();

    let signatures: Vec<serde_json::Value> = ni
        .signatures
        .iter()
        .filter_map(|s| {
            let (key_name, sig) = s.split_once(':')?;
            Some(serde_json::json!({
                "keyName": key_name,
                "sig": sig,
            }))
        })
        .collect();

    let deriver = ni
        .deriver
        .as_ref()
        .map(|d| serde_json::Value::String(d.clone()));

    let json = serde_json::json!({
        "version": 3,
        "storeDir": store_dir,
        "storePath": ni.store_path,
        "url": ni.url,
        "compression": ni.compression,
        "narHash": ni.nar_hash,
        "narSize": ni.nar_size,
        "fileHash": if ni.file_hash.is_empty() { None } else { Some(&ni.file_hash) },
        "fileSize": if ni.file_size == 0 { None } else { Some(ni.file_size) },
        "downloadHash": serde_json::Value::Null,
        "downloadSize": serde_json::Value::Null,
        "references": references,
        "deriver": deriver,
        "registrationTime": serde_json::Value::Null,
        "signatures": signatures,
        "ca": ni.ca,
        "ultimate": false,
    });

    serde_json::to_string_pretty(&json).unwrap_or_default()
}

/// Standard 404 response with proper error headers.
fn not_found_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        ],
        "not found",
    )
        .into_response()
}

/// GET /nar/{file}
///
/// Streams NAR data directly from storage to the client. Only one chunk's
/// worth of data is in memory at a time (for CAS backends). Range requests
/// on uncompressed NARs are streamed too, skipping to the requested bytes;
/// other Range requests fall back to buffered reads.
pub async fn get_nar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Response {
    if !is_valid_nar_filename(&file) {
        return not_found_response();
    }

    let content_type = if file.ends_with(".zst") {
        "application/zstd"
    } else if file.ends_with(".xz") {
        "application/x-xz"
    } else {
        "application/x-nix-nar"
    };

    let nar_path = format!("nar/{file}");
    let has_range = headers.get(header::RANGE).is_some();

    // Probe whether the NAR exists before starting to stream. This avoids
    // returning 200 with an empty body for missing NARs.
    let nar_path_probe = nar_path.clone();
    let st_probe = Arc::clone(&state);
    let nar_exists = tokio::task::spawn_blocking(move || {
        st_probe.storage.has_nar(&nar_path_probe).unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if !nar_exists {
        return not_found_response();
    }

    let hash = file.split('.').next().unwrap_or(&file);

    // Acquire a NAR semaphore permit to bound concurrent memory usage.
    let Ok(permit) = state.nar_semaphore.clone().acquire_owned().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "server shutting down").into_response();
    };

    if has_range {
        return get_nar_range(state, headers, file, nar_path, content_type, permit).await;
    }

    // Stream the NAR through a channel so only one file's worth of data is
    // in memory at a time. The blocking thread writes into a ChannelWriter;
    // we receive fixed-size chunks and forward them as a streaming body.
    //
    // Buffer up to 4 chunks (~256 KiB) to keep the writer from stalling
    // while the async side drains to the network.
    const STREAM_CHUNK_SIZE: usize = 64 * 1024;
    let (chunk_tx, chunk_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);

    let storage_state = Arc::clone(&state);
    let file_clone = file.clone();
    let nar_path_clone = nar_path.clone();

    // Spawn the writer on the blocking pool.
    tokio::task::spawn_blocking(move || {
        let _permit = permit; // keep permit alive during write
        if let Err(e) =
            storage_state
                .storage
                .stream_nar_chunks(&nar_path_clone, STREAM_CHUNK_SIZE, &chunk_tx)
        {
            tracing::error!("NAR streaming write failed for {}: {e}", file_clone);
        }
        // chunk_tx is dropped here → receiver will see disconnected.
    });

    // Record access for GC tracking.
    if let Some(ref tracker) = state.gc_tracker {
        tracker.record_access(hash);
    }

    state.metrics.nar_downloads_total.inc();

    let body = channel_body(chunk_rx);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "max-age=31536000")
        .body(body)
        .unwrap()
        .into_response()
}

/// Turn the receiving end of a `ChannelWriter` into a streaming body.
fn channel_body(chunk_rx: std::sync::mpsc::Receiver<Vec<u8>>) -> axum::body::Body {
    let stream = futures::stream::unfold(chunk_rx, |rx| async move {
        // Yield to the runtime so the blocking writer can make progress.
        let result = tokio::task::spawn_blocking(move || match rx.recv() {
            Ok(chunk) => Some((chunk, rx)),
            Err(_) => None, // channel closed
        })
        .await
        .ok()
        .flatten();

        result.map(|(chunk, rx)| (Ok::<_, std::io::Error>(chunk), rx))
    });
    axum::body::Body::from_stream(stream)
}

/// `Write` adapter that drops the first `skip` bytes, passes the next
/// `remaining` through, and then fails so the NAR writer stops early.
struct RangeWriter<W> {
    inner: W,
    skip: u64,
    remaining: u64,
}

impl<W: std::io::Write> std::io::Write for RangeWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::other("range complete"));
        }
        let skipped = self.skip.min(data.len() as u64) as usize;
        self.skip -= skipped as u64;
        let rest = &data[skipped..];
        let take = self.remaining.min(rest.len() as u64) as usize;
        self.inner.write_all(&rest[..take])?;
        self.remaining -= take as u64;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Range request for a NAR. Uncompressed NARs have a known length
/// (`NarSize`), so the range is streamed by regenerating the NAR and
/// skipping to it. Anything else falls back to `get_nar_buffered`.
async fn get_nar_range(
    state: Arc<AppState>,
    headers: HeaderMap,
    file: String,
    nar_path: String,
    content_type: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let hash = file.split('.').next().unwrap_or(&file).to_owned();
    let st = Arc::clone(&state);
    let lookup_hash = hash.clone();
    let narinfo = tokio::task::spawn_blocking(move || st.storage.get_narinfo(&lookup_hash))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    let total = narinfo
        .filter(|ni| ni.compression == "none" && file.ends_with(".nar") && ni.nar_size > 0)
        .map(|ni| ni.nar_size);
    let range = total.and_then(|total| {
        let header = headers.get(header::RANGE)?.to_str().ok()?;
        let (start, end) = parse_range_header(header, usize::try_from(total).ok()?)?;
        Some((start as u64, end as u64, total))
    });
    let Some((start, end, total)) = range else {
        return get_nar_buffered(state, headers, file, nar_path, content_type, permit).await;
    };

    const STREAM_CHUNK_SIZE: usize = 64 * 1024;
    let (chunk_tx, chunk_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    let st = Arc::clone(&state);
    let file_clone = file.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut writer = RangeWriter {
            inner: ChannelWriter::new(STREAM_CHUNK_SIZE, chunk_tx),
            skip: start,
            remaining: end - start + 1,
        };
        let result = st.storage.write_nar_to(&nar_path, &mut writer);
        // Stopping early once the range is sent shows up as an error.
        if writer.remaining > 0
            && let Err(e) = result
        {
            tracing::error!("NAR range streaming failed for {file_clone}: {e}");
            return;
        }
        let _ = writer.inner.flush_final();
    });

    if let Some(ref tracker) = state.gc_tracker {
        tracker.record_access(&hash);
    }
    state.metrics.nar_downloads_total.inc();
    state
        .metrics
        .nar_download_bytes_total
        .inc_by(end - start + 1);

    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, end - start + 1)
        .header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        )
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "max-age=31536000")
        .body(channel_body(chunk_rx))
        .unwrap()
        .into_response()
}

/// Buffered NAR download for Range requests.
async fn get_nar_buffered(
    state: Arc<AppState>,
    headers: HeaderMap,
    file: String,
    nar_path: String,
    content_type: &str,
    _permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    let storage_state = Arc::clone(&state);
    let nar_result = tokio::task::spawn_blocking(move || storage_state.storage.get_nar(&nar_path))
        .await
        .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    match nar_result {
        Ok(Some(data)) => {
            state.metrics.nar_downloads_total.inc();

            if let Some(ref tracker) = state.gc_tracker {
                let hash = file.split('.').next().unwrap_or(&file);
                tracker.record_access(hash);
            }

            let total_len = data.len();

            if let Some(range) = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| parse_range_header(s, total_len))
            {
                let (start, end) = range;
                let slice = data[start..=end].to_vec();
                let content_range = format!("bytes {start}-{end}/{total_len}");

                state
                    .metrics
                    .nar_download_bytes_total
                    .inc_by(slice.len() as u64);

                (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        (header::CONTENT_TYPE, content_type.to_owned()),
                        (header::CONTENT_LENGTH, slice.len().to_string()),
                        (header::CONTENT_RANGE, content_range),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                        (header::CACHE_CONTROL, "max-age=31536000".to_owned()),
                    ],
                    slice,
                )
                    .into_response()
            } else {
                state
                    .metrics
                    .nar_download_bytes_total
                    .inc_by(total_len as u64);

                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, content_type.to_owned()),
                        (header::CONTENT_LENGTH, total_len.to_string()),
                        (header::ACCEPT_RANGES, "bytes".to_owned()),
                        (header::CACHE_CONTROL, "max-age=31536000".to_owned()),
                    ],
                    data,
                )
                    .into_response()
            }
        },
        Ok(None) => not_found_response(),
        Err(e) => {
            tracing::error!("NAR fetch failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        },
    }
}

/// Parse a `Range: bytes=start-end` header, returning `(start, end)` inclusive.
///
/// Supports `bytes=N-` (from N to end) and `bytes=N-M` (from N to M inclusive).
/// Does not support multipart ranges.
fn parse_range_header(header: &str, total: usize) -> Option<(usize, usize)> {
    let range = header.strip_prefix("bytes=")?;
    let (start_str, end_str) = range.split_once('-')?;

    let start: usize = start_str.parse().ok()?;
    let end: usize = if end_str.is_empty() {
        total.saturating_sub(1)
    } else {
        end_str.parse().ok()?
    };

    if start >= total || end >= total || start > end {
        return None;
    }

    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_writer_passes_only_the_range() {
        use std::io::Write;
        let data: Vec<u8> = (0..=255u8).collect();
        let mut w = RangeWriter {
            inner: Vec::new(),
            skip: 10,
            remaining: 100,
        };
        // Uneven writes that straddle both boundaries.
        let mut result = Ok(());
        for piece in data.chunks(7) {
            result = w.write_all(piece);
            if result.is_err() {
                break;
            }
        }
        assert!(result.is_err(), "writer should stop after the range");
        assert_eq!(w.remaining, 0);
        assert_eq!(w.inner, data[10..110]);
    }

    #[test]
    fn parse_range_from_start() {
        assert_eq!(parse_range_header("bytes=0-99", 1000), Some((0, 99)));
    }

    #[test]
    fn parse_range_open_end() {
        assert_eq!(parse_range_header("bytes=500-", 1000), Some((500, 999)));
    }

    #[test]
    fn parse_range_middle() {
        assert_eq!(parse_range_header("bytes=100-200", 1000), Some((100, 200)));
    }

    #[test]
    fn parse_range_invalid_start_past_end() {
        assert_eq!(parse_range_header("bytes=1000-", 1000), None);
    }

    #[test]
    fn parse_range_invalid_reversed() {
        assert_eq!(parse_range_header("bytes=200-100", 1000), None);
    }

    #[test]
    fn parse_range_not_bytes() {
        assert_eq!(parse_range_header("items=0-10", 1000), None);
    }

    #[test]
    fn narinfo_json_format() {
        let ni = crate::storage::NarInfo {
            store_path: "/nix/store/abc123-hello-2.12.1".to_owned(),
            url: "nar/abc123.nar".to_owned(),
            compression: "none".to_owned(),
            file_hash: String::new(),
            file_size: 0,
            nar_hash: "sha256:deadbeef".to_owned(),
            nar_size: 196040,
            references: vec!["abc123-hello-2.12.1".to_owned()],
            deriver: Some("xyz-hello.drv".to_owned()),
            signatures: vec!["cache-1:base64sig==".to_owned()],
            ca: None,
        };

        let json_str = narinfo_to_json(&ni, "/nix/store");
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();

        assert_eq!(parsed["version"], 3);
        assert_eq!(parsed["storeDir"], "/nix/store");
        assert_eq!(parsed["storePath"], "/nix/store/abc123-hello-2.12.1");
        assert_eq!(parsed["narSize"], 196040);
        assert_eq!(parsed["signatures"][0]["keyName"], "cache-1");
        assert_eq!(parsed["signatures"][0]["sig"], "base64sig==");
        assert_eq!(parsed["ultimate"], false);
        assert!(parsed["fileHash"].is_null());
        assert!(parsed["ca"].is_null());
    }

    #[test]
    fn valid_store_hash() {
        // 32-char nix base32 hash (no e, o, t, u)
        assert!(is_valid_store_hash("0123456789abcdfghijklmnpqrsvwxyz"));
        assert!(is_valid_store_hash("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn invalid_store_hash_wrong_length() {
        assert!(!is_valid_store_hash("abc"));
        assert!(!is_valid_store_hash(""));
        assert!(!is_valid_store_hash("0123456789abcdfghijklmnpqrsvwxyza")); // 33 chars
    }

    #[test]
    fn invalid_store_hash_forbidden_chars() {
        // 'e' is not in nix base32
        assert!(!is_valid_store_hash("e123456789abcdfghijklmnpqrsvwxy"));
        // 'o' is not in nix base32
        assert!(!is_valid_store_hash("o123456789abcdfghijklmnpqrsvwxy"));
        // 't' is not in nix base32
        assert!(!is_valid_store_hash("t123456789abcdfghijklmnpqrsvwxy"));
        // 'u' is not in nix base32
        assert!(!is_valid_store_hash("u123456789abcdfghijklmnpqrsvwxy"));
    }
}
