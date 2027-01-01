//! Local substituter proxy for transparent nix integration.
//!
//! Runs a lightweight HTTP server implementing the nix binary cache protocol.
//! Nix talks to it via `substituters = http://localhost:PORT`. The proxy
//! batches narinfo queries, negotiates with the upstream ekapkgs server using
//! the gRPC protocol, and proxies NAR downloads.
//!
//! Usage:
//!   ekapkgs substituter --port 7422
//!   # then in nix.conf or flake:
//!   substituters = http://localhost:7422

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ekapkgs_protocol::ekapkgs::v1::{NegotiateResponse, PathManifestEntry};
use tokio::sync::Mutex;

use crate::config::ClientConfig;

/// How long to cache negotiate results before re-querying.
const CACHE_TTL: Duration = Duration::from_secs(300);

/// A cached negotiate answer for one hash: the entry, or `None` if the
/// upstream doesn't have the path.
type CachedNarinfo = (Option<PathManifestEntry>, Instant);

/// Shared state for the proxy server.
struct ProxyState {
    /// gRPC client for the upstream ekapkgs server, sharing one connection.
    upstream: crate::negotiate::Client,
    /// HTTP client for proxying NAR downloads.
    http_client: reqwest::Client,
    /// Cache of negotiate results, hits and misses: hash → (entry, fetched_at).
    narinfo_cache: Mutex<HashMap<String, CachedNarinfo>>,
    /// The upstream server's base HTTP URL (for NAR proxying).
    upstream_http: String,
}

impl ProxyState {
    /// Look up a narinfo, negotiating with upstream if not cached.
    async fn get_narinfo(&self, hash: &str) -> Option<PathManifestEntry> {
        // Check cache first.
        {
            let cache = self.narinfo_cache.lock().await;
            if let Some((entry, fetched_at)) = cache.get(hash) {
                if fetched_at.elapsed() < CACHE_TTL {
                    return entry.clone();
                }
            }
        }

        // Not cached — negotiate with upstream.
        self.negotiate_for_hash(hash).await;

        // Check cache again after negotiation.
        let cache = self.narinfo_cache.lock().await;
        cache.get(hash).and_then(|(entry, _)| entry.clone())
    }

    /// Negotiate with the upstream server for a single hash.
    /// Caches all results from the response.
    async fn negotiate_for_hash(&self, hash: &str) {
        let mut client = self.upstream.clone();
        let response = match crate::negotiate::negotiate(
            &mut client,
            vec![hash.to_owned()],
            Vec::new(),
            false,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Negotiate failed for {hash}: {e}");
                return;
            },
        };

        self.cache_response(&response).await;
    }

    /// Cache all entries, and all misses, from a negotiate response.
    async fn cache_response(&self, response: &NegotiateResponse) {
        let now = Instant::now();
        let mut cache = self.narinfo_cache.lock().await;
        for entry in &response.available {
            if let Some(hash) = ekapkgs_nix::store::store_path_hash(&entry.store_path) {
                cache.insert(hash.to_owned(), (Some(entry.clone()), now));
            }
        }
        for hash in &response.unavailable {
            cache.insert(hash.clone(), (None, now));
        }
    }
}

pub fn execute(port: u16, upstream: Option<String>) -> color_eyre::Result<()> {
    let config = ClientConfig::load()?;

    let upstream_url = match upstream {
        Some(url) => url,
        None => {
            let cache = config.primary_cache().ok_or_else(|| {
                color_eyre::eyre::eyre!(
                    "no cache configured — use --upstream or configure in config.toml"
                )
            })?;
            cache.url.clone()
        },
    };

    // Derive the HTTP base URL from the upstream gRPC URL.
    let upstream_http = upstream_url
        .replace("grpc://", "http://")
        .replace("grpcs://", "https://");

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let state = Arc::new(ProxyState {
            upstream: crate::negotiate::connect_lazy(&upstream_url)?,
            http_client: reqwest::Client::new(),
            narinfo_cache: Mutex::new(HashMap::new()),
            upstream_http,
        });

        let app = Router::new()
            .route("/nix-cache-info", get(nix_cache_info))
            .route("/{hash_narinfo}", get(get_narinfo))
            .route("/nar/{file}", get(get_nar))
            .with_state(state);

        let addr = format!("127.0.0.1:{port}");
        tracing::info!("Substituter proxy listening on http://{addr}");
        tracing::info!("Add to nix.conf: substituters = http://{addr}");

        let listener = tokio::net::TcpListener::bind(&addr).await?;
        axum::serve(listener, app).await?;

        Ok(())
    })
}

/// GET /nix-cache-info
async fn nix_cache_info() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/x-nix-cache-info")],
        "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 20\n",
    )
}

/// GET /{hash}.narinfo
async fn get_narinfo(
    State(state): State<Arc<ProxyState>>,
    Path(hash_narinfo): Path<String>,
) -> Response {
    let hash = hash_narinfo
        .strip_suffix(".narinfo")
        .unwrap_or(&hash_narinfo);

    let Some(entry) = state.get_narinfo(hash).await else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };

    // Nix fetches the NAR from `URL`, so don't pass on anything the
    // upstream sent that could point elsewhere or add narinfo lines.
    if let Err(e) = crate::manifest_entry::validate(&entry) {
        tracing::warn!("Upstream sent an invalid entry for {hash}: {e}");
        return (StatusCode::BAD_GATEWAY, "invalid upstream entry").into_response();
    }
    let narinfo = crate::download::build_narinfo_text(&entry);

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/x-nix-narinfo")],
        narinfo,
    )
        .into_response()
}

/// GET /nar/{file}
async fn get_nar(State(state): State<Arc<ProxyState>>, Path(file): Path<String>) -> Response {
    // Proxy the NAR download to the upstream server.
    let nar_url = format!("{}/nar/{file}", state.upstream_http);

    let resp = match state.http_client.get(&nar_url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("NAR proxy failed: {e}");
            return (StatusCode::BAD_GATEWAY, "upstream error").into_response();
        },
    };

    if !resp.status().is_success() {
        return (
            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            "upstream error",
        )
            .into_response();
    }

    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/x-nix-nar")
        .to_owned();

    // Stream the NAR through rather than buffering it.
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        axum::body::Body::from_stream(resp.bytes_stream()),
    )
        .into_response()
}
