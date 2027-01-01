pub mod chunks;
pub mod compat;
pub mod delta;
pub mod listing;
pub mod logs;
pub mod negotiate;
pub mod serve;
pub mod upload;

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The client's address, when the listener records it (TCP, not Unix
/// sockets). Logged with failed or slow requests to say where they came from.
#[derive(Clone, Copy, Debug)]
pub struct Peer(pub Option<std::net::SocketAddr>);

impl Peer {
    pub fn from_extensions(extensions: &axum::http::Extensions) -> Self {
        Self(
            extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0),
        )
    }
}

impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(addr) => write!(f, "{addr}"),
            None => f.write_str("unknown peer"),
        }
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::from_extensions(&parts.extensions))
    }
}

/// Standard 404 response: plain text, never cached.
pub fn not_found() -> Response {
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

/// Log `e` with `ctx` and answer 500 "internal error", leaving the details
/// out of the response.
pub fn internal_error(ctx: &str, e: impl std::fmt::Display) -> Response {
    tracing::error!("{ctx}: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

/// HTML-escape a string to prevent XSS.
pub fn html_escape(s: &str) -> String {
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

/// Loose hash validation for non-store-path contexts (NAR filenames,
/// uploaded narinfo names): non-empty, lowercase ASCII letters and digits.
pub fn is_valid_nix_hash(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Validate that a NAR filename is safe: `{hash}.nar` or
/// `{hash}.nar.{xz,zst}`, with no path separators or traversal.
pub fn is_valid_nar_filename(s: &str) -> bool {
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

/// Whether an `Accept-Encoding` header value accepts `encoding`. An explicit
/// `q=0` is an opt-out.
pub fn accepts_encoding(header: &str, encoding: &str) -> bool {
    for part in header.split(',') {
        let part = part.trim();
        let (name, params) = part.split_once(';').unwrap_or((part, ""));
        if name.trim().eq_ignore_ascii_case(encoding) {
            let params = params.trim();
            if let Some(q_str) = params
                .strip_prefix("q=")
                .or_else(|| params.strip_prefix("Q="))
            {
                let q = q_str.trim();
                if q == "0" || q == "0.0" || q == "0.00" || q == "0.000" {
                    return false;
                }
            }
            return true;
        }
    }
    false
}

impl crate::AppState {
    /// Record a read of `hash` for GC, when GC is enabled.
    pub fn record_access(&self, hash: &str) {
        if let Some(tracker) = &self.gc_tracker {
            tracker.record_access(hash);
        }
    }

    /// The castore backend, when that is the configured storage.
    pub fn castore(&self) -> Option<&crate::storage::castore::CastoreBackend> {
        self.storage.as_any().downcast_ref()
    }
}

/// An error and its sources, joined with ": ". Body read errors only say
/// why the connection failed (reset, timed out) in their sources.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let msg = s.to_string();
        // Some wrappers repeat their source's message in their own.
        if !out.ends_with(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        source = s.source();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_encoding_simple() {
        assert!(accepts_encoding("gzip, bzip2, zstd", "bzip2"));
        assert!(accepts_encoding("bzip2", "bzip2"));
        assert!(!accepts_encoding("gzip, zstd", "bzip2"));
    }

    #[test]
    fn accepts_encoding_q_zero() {
        assert!(!accepts_encoding("bzip2;q=0", "bzip2"));
        assert!(!accepts_encoding("bzip2; q=0", "bzip2"));
        assert!(!accepts_encoding("bzip2;Q=0", "bzip2"));
        assert!(!accepts_encoding("zstd;q=0.000", "zstd"));
    }

    #[test]
    fn accepts_encoding_q_nonzero() {
        assert!(accepts_encoding("bzip2;q=0.5", "bzip2"));
        assert!(accepts_encoding("bzip2; q=1", "bzip2"));
    }

    #[test]
    fn nar_filenames() {
        assert!(is_valid_nar_filename("abc123.nar"));
        assert!(is_valid_nar_filename("abc123.nar.xz"));
        assert!(is_valid_nar_filename("abc123.nar.zst"));
        assert!(!is_valid_nar_filename("abc123.nar.gz"));
        assert!(!is_valid_nar_filename("../abc.nar"));
        assert!(!is_valid_nar_filename("ABC.nar"));
        assert!(!is_valid_nar_filename(".nar"));
    }
}
