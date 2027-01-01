//! HTTP router construction and middleware.

use std::sync::Arc;

use axum::Router;
use axum::routing::get;

use crate::{AppState, api, compression, config, http_metrics};

/// Add security headers to all HTTP responses.
async fn security_headers(mut response: axum::response::Response) -> axum::response::Response {
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().unwrap(),
    );
    headers.insert(axum::http::header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; style-src 'unsafe-inline'"
            .parse()
            .unwrap(),
    );
    response
}

async fn metrics_handler(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        state.metrics.render(),
    )
}

/// Time budgets for HTTP requests, measured until the response headers.
#[derive(Clone, Copy)]
pub(crate) struct RequestTimeouts {
    /// Every request except uploads.
    pub(crate) request: std::time::Duration,
    /// Uploads (every PUT). A NAR upload waits for an ingest slot, then
    /// transfers and ingests the body, which for a large NAR takes minutes.
    /// A narinfo write waits for the store's write lock and isn't cancelled
    /// by the timeout, so under the general budget a 408 reported writes that
    /// went on to succeed.
    pub(crate) upload: std::time::Duration,
}

/// Fail a request with 408 once its time budget runs out.
async fn apply_request_timeout(
    axum::extract::State(timeouts): axum::extract::State<RequestTimeouts>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let is_upload = req.method() == axum::http::Method::PUT;
    let (budget, setting) = if is_upload {
        (timeouts.upload, "upload_request_timeout_secs")
    } else {
        (timeouts.request, "client_request_timeout_secs")
    };
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let peer = api::Peer::from_extensions(req.extensions());
    match tokio::time::timeout(budget, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => {
            // Work already handed to the blocking pool isn't cancelled.
            let note = if is_upload {
                "; a write already in progress still completes"
            } else {
                ""
            };
            tracing::warn!(
                "{method} {path} from {peer} ran past its {budget:?} budget (server.{setting}); \
                 replied 408{note}"
            );
            axum::http::StatusCode::REQUEST_TIMEOUT.into_response()
        },
    }
}

pub(crate) fn build_http_router(
    state: Arc<AppState>,
    compression_config: config::CompressionConfig,
    enable_metrics: bool,
    timeouts: RequestTimeouts,
) -> Router {
    use axum::extract::DefaultBodyLimit;

    // 1 MiB limit for narinfo metadata uploads.
    const NARINFO_BODY_LIMIT: usize = 1024 * 1024;
    // 16 MiB limit for CAS chunk uploads.
    const CHUNK_BODY_LIMIT: usize = 16 * 1024 * 1024;

    let mut router = Router::new()
        .route("/", get(api::compat::root))
        .route("/health", get(api::compat::health))
        .route("/version", get(api::compat::version))
        .route("/nix-cache-info", get(api::compat::nix_cache_info))
        .route("/ekapkgs-cache-info", get(api::compat::ekapkgs_cache_info))
        .route("/api/v1/cache-info", get(api::compat::cache_info))
        .route(
            "/api/v1/tokens",
            axum::routing::post(api::compat::create_token),
        )
        .route(
            "/{hash_narinfo}",
            get(api::compat::get_narinfo)
                .put(api::upload::put_narinfo)
                .layer(DefaultBodyLimit::max(NARINFO_BODY_LIMIT)),
        )
        .route(
            "/nar/{file}",
            get(api::compat::get_nar)
                .put(api::upload::put_nar)
                .layer(DefaultBodyLimit::max(api::upload::NAR_BODY_LIMIT)),
        )
        .route("/serve/{hash}/{*tail}", get(api::serve::get_serve))
        .route("/log/{drv}", get(api::logs::get_log))
        .route(
            "/cas/chunk/{b3hex}",
            get(api::chunks::get_chunk)
                .put(api::chunks::put_chunk)
                .layer(DefaultBodyLimit::max(CHUNK_BODY_LIMIT)),
        )
        .route(
            "/delta/{base_hash}/{target_hash}",
            get(api::delta::get_delta),
        );

    if enable_metrics {
        router = router.route("/metrics", get(metrics_handler));
    }

    // Limit concurrent in-flight requests to prevent resource exhaustion
    // under load. Requests beyond this limit are queued by tower.
    // Kept moderate since memory-heavy operations (NAR serving) have their
    // own dedicated semaphore.
    let max_concurrent = std::thread::available_parallelism()
        .map(std::num::NonZero::get)
        .unwrap_or(8)
        * 8;

    let router = router
        .layer(tower::limit::ConcurrencyLimitLayer::new(max_concurrent))
        .layer(axum::middleware::from_fn_with_state(
            timeouts,
            apply_request_timeout,
        ))
        // Outside the timeout, so requests that time out are counted (as 408)
        // instead of vanishing from the metrics.
        .layer(http_metrics::HttpMetricsLayer::new(
            state.metrics.http_requests_total.clone(),
            state.metrics.http_request_duration_seconds.clone(),
        ))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(state);

    if compression_config.enable {
        router.layer(compression::ZstdCompressionLayer::new(compression_config))
    } else {
        router
    }
}
