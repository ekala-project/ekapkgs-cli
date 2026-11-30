use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::AppState;

/// Validate that a string looks like a nix store hash: only lowercase alphanumeric.
fn is_valid_nix_hash(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Validate that a narinfo URL field is safe: `nar/{hash}.nar[.{ext}]`.
/// Rejects path traversal and unexpected URL patterns.
fn is_valid_nar_url(s: &str) -> bool {
    // Must start with "nar/" and the remainder must be a valid NAR filename.
    match s.strip_prefix("nar/") {
        Some(filename) => is_valid_nar_filename(filename),
        None => false,
    }
}

/// Validate that a NAR filename is safe: `{hash}.nar` or `{hash}.nar.{compression}`.
fn is_valid_nar_filename(s: &str) -> bool {
    // Must not contain path separators or traversal.
    if s.contains('/') || s.contains('\\') || s.contains("..") {
        return false;
    }

    // Expected formats: {hash}.nar, {hash}.nar.xz, {hash}.nar.zst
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

/// Validate the bearer token against the configured write tokens.
#[allow(clippy::result_large_err)]
pub async fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let tokens = state.write_tokens.read().await;
    if tokens.is_empty() {
        return Err((StatusCode::FORBIDDEN, "push not enabled").into_response());
    }

    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    match auth {
        Some(token) if tokens.contains(&token.to_owned()) => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "invalid or missing token").into_response()),
    }
}

/// PUT /{hash}.narinfo
pub async fn put_narinfo(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(hash_narinfo): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(e) = check_auth(&state, &headers).await {
        return e;
    }

    let hash = hash_narinfo
        .strip_suffix(".narinfo")
        .unwrap_or(&hash_narinfo);

    if !is_valid_nix_hash(hash) {
        return (StatusCode::BAD_REQUEST, "invalid hash").into_response();
    }

    let Ok(content) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid utf-8").into_response();
    };

    // Re-sign the narinfo with our key before storing.
    let narinfo = match crate::storage::NarInfo::parse(content) {
        Some(mut ni) => {
            // Verify the narinfo's StorePath hash matches the URL hash.
            match ni.store_path_hash() {
                Some(sp_hash) if sp_hash == hash => {},
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "narinfo StorePath hash does not match URL",
                    )
                        .into_response();
                },
            }

            // Validate the URL field to prevent path traversal via stored narinfo.
            if !is_valid_nar_url(&ni.url) {
                return (StatusCode::BAD_REQUEST, "invalid narinfo URL field").into_response();
            }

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
        None => return (StatusCode::BAD_REQUEST, "invalid narinfo").into_response(),
    };

    let signed_content = narinfo.to_narinfo_string();

    // Storing a narinfo takes the castore write lock, which a concurrent NAR
    // ingest can hold for seconds. Bound how many uploads wait on it and keep
    // the wait on the blocking pool so the async workers stay free to accept
    // connections and answer reads.
    let Ok(permit) = state.narinfo_write_semaphore.clone().acquire_owned().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "server shutting down").into_response();
    };
    let st = Arc::clone(&state);
    let hash_owned = hash.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        st.storage.put_narinfo(&hash_owned, &signed_content)
    })
    .await
    .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    match result {
        Ok(true) => {
            state.metrics.push_narinfo_total.inc();
            // Register with GC tracker if present.
            if let Some(ref tracker) = state.gc_tracker {
                tracker.record_access(hash);
            }
            tracing::debug!("Stored narinfo for {hash}");
            (StatusCode::OK, "ok").into_response()
        },
        Ok(false) => (StatusCode::METHOD_NOT_ALLOWED, "read-only backend").into_response(),
        Err(e) => {
            tracing::error!("Failed to store narinfo: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        },
    }
}

/// Largest NAR accepted by `PUT /nar/{file}`.
pub const NAR_BODY_LIMIT: usize = 8 * 1024 * 1024 * 1024;

/// Body frames buffered between the HTTP connection and the ingest. Frames
/// are at most a few hundred KiB, so this bounds an upload's buffered data
/// to a few MiB.
const UPLOAD_CHANNEL_FRAMES: usize = 8;

/// Why an upload body couldn't be read in full.
enum BodyError {
    TooLarge,
    Read(String),
}

/// Forward the body's data frames to `tx` until it ends, the ingest stops
/// reading (receiver dropped), or it exceeds `NAR_BODY_LIMIT`. Errors are
/// also sent down the channel so the ingest stops. Returns the bytes read.
async fn pump_body(
    body: axum::body::Body,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
) -> Result<u64, BodyError> {
    use http_body_util::BodyExt;

    let mut body = body;
    let mut total = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(e) => {
                let msg = e.to_string();
                let _ = tx.send(Err(std::io::Error::other(msg.clone()))).await;
                return Err(BodyError::Read(msg));
            },
        };
        let Ok(data) = frame.into_data() else {
            continue; // trailers
        };
        total += data.len() as u64;
        if total > NAR_BODY_LIMIT as u64 {
            let _ = tx
                .send(Err(std::io::Error::other("NAR exceeds the size limit")))
                .await;
            return Err(BodyError::TooLarge);
        }
        if tx.send(Ok(data)).await.is_err() {
            // The ingest stopped early (e.g. invalid NAR); its error is
            // reported instead.
            break;
        }
    }
    Ok(total)
}

/// Blocking `Read` over body frames sent by `pump_body`.
struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
    current: Bytes,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
        }
    }
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(data)) => self.current = data,
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        bytes::Buf::advance(&mut self.current, n);
        Ok(n)
    }
}

/// PUT /nar/{file}
pub async fn put_nar(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(file): Path<String>,
    body: axum::body::Body,
) -> Response {
    if let Err(e) = check_auth(&state, &headers).await {
        return e;
    }

    if !is_valid_nar_filename(&file) {
        return (StatusCode::BAD_REQUEST, "invalid nar filename").into_response();
    }

    // Acquire a push semaphore permit to bound concurrent ingestion memory.
    // Take it before reading the body: queued uploads then wait with their
    // data still on the socket, rather than each holding a full NAR in memory.
    let Ok(permit) = state.push_semaphore.clone().acquire_owned().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "server shutting down").into_response();
    };

    let nar_path = format!("nar/{file}");

    // Stream the body into the ingest instead of collecting it: the ingest
    // chunks and stores files as they arrive, so an upload holds a few
    // frames in memory rather than the whole NAR (twice, once parsed).
    // Ingest runs on the blocking pool: it does file I/O and compression,
    // and on an async worker it would stall that worker for the whole upload.
    let (tx, rx) = tokio::sync::mpsc::channel(UPLOAD_CHANNEL_FRAMES);
    let st = Arc::clone(&state);
    let ingest = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut reader = ChannelReader::new(rx);
        st.storage.put_nar_from(&nar_path, &mut reader)
    });
    let pumped = pump_body(body, tx).await;
    let result = ingest
        .await
        .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    // A body error explains an ingest failure better than the ingest's own
    // "unexpected end of NAR".
    let nar_bytes = match pumped {
        Ok(n) => n,
        Err(BodyError::TooLarge) => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "NAR too large").into_response();
        },
        Err(BodyError::Read(e)) => {
            tracing::debug!("failed to read NAR body for {file}: {e}");
            return (StatusCode::BAD_REQUEST, "failed to read request body").into_response();
        },
    };

    match result {
        Ok(true) => {
            state.metrics.push_nar_total.inc();
            state.metrics.push_nar_bytes_total.inc_by(nar_bytes);
            if let Some(ref tracker) = state.gc_tracker {
                let hash = file.split('.').next().unwrap_or(&file);
                tracker.record_access(hash);
            }
            tracing::debug!("Stored NAR {file}");
            (StatusCode::OK, "ok").into_response()
        },
        Ok(false) => (StatusCode::METHOD_NOT_ALLOWED, "read-only backend").into_response(),
        Err(e) => {
            tracing::error!("Failed to store NAR: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        },
    }
}
