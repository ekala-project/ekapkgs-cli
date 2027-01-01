use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::internal_error;
use crate::AppState;

/// GET /cas/chunk/{b3hex}
/// Download a single chunk by its blake3 hex digest.
pub async fn get_chunk(State(state): State<Arc<AppState>>, Path(b3hex): Path<String>) -> Response {
    if !state.storage.supports_cas() {
        return (StatusCode::NOT_FOUND, "CAS not available").into_response();
    }

    let Some(digest) = hex_decode(&b3hex) else {
        return (StatusCode::BAD_REQUEST, "invalid digest").into_response();
    };

    // Reading a chunk queries SQLite and reads (and maybe decompresses) a
    // file, so keep it off the async workers.
    let st = Arc::clone(&state);
    let fetched = tokio::task::spawn_blocking(move || st.storage.get_chunk(&digest))
        .await
        .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    match fetched {
        Ok(Some(data)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            data,
        )
            .into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "chunk not found").into_response(),
        Err(e) => internal_error("chunk fetch failed", e),
    }
}

/// PUT /cas/chunk/{b3hex}
/// Upload a single chunk. Verifies the blake3 digest matches.
pub async fn put_chunk(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(b3hex): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(e) = crate::api::upload::check_auth(&state, &headers).await {
        return e;
    }

    if !state.storage.supports_cas() {
        return (StatusCode::NOT_FOUND, "CAS not available").into_response();
    }

    let Some(expected_digest) = hex_decode(&b3hex) else {
        return (StatusCode::BAD_REQUEST, "invalid digest").into_response();
    };

    // Verify the blake3 hash matches.
    let actual_hash = blake3::hash(&body);
    if actual_hash.as_bytes() != &expected_digest {
        return (StatusCode::BAD_REQUEST, "digest mismatch").into_response();
    }

    // Store the chunk via the CastoreBackend. Storing takes the castore write
    // lock, so run it on the blocking pool rather than an async worker.
    let st = Arc::clone(&state);
    let stored =
        tokio::task::spawn_blocking(move || st.castore().map(|castore| castore.store_chunk(&body)))
            .await
            .unwrap_or_else(|e| Some(Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}"))));

    match stored {
        Some(Ok(_)) => (StatusCode::OK, "ok").into_response(),
        Some(Err(e)) => internal_error("chunk store failed", e),
        None => (StatusCode::NOT_FOUND, "CAS not available").into_response(),
    }
}

/// Decode a 64-character hex string (either case) to a 32-byte digest.
fn hex_decode(hex: &str) -> Option<[u8; 32]> {
    data_encoding::HEXLOWER_PERMISSIVE
        .decode(hex.as_bytes())
        .ok()?
        .try_into()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_decode_accepts_only_32_byte_hex() {
        let hex = "00".repeat(31) + "fF";
        let mut expected = [0u8; 32];
        expected[31] = 0xff;
        assert_eq!(hex_decode(&hex), Some(expected));
        assert_eq!(hex_decode(&"00".repeat(31)), None);
        assert_eq!(hex_decode(&"zz".repeat(32)), None);
        // Multibyte characters used to panic on a char-boundary slice.
        assert_eq!(hex_decode(&("é".repeat(32))), None);
        assert_eq!(hex_decode(&format!("{}é", "0".repeat(62))), None);
    }
}
