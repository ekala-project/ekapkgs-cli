//! Prometheus metrics for the binary cache server.

use prometheus::{
    Encoder, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, Registry,
    TextEncoder, register_histogram_vec_with_registry, register_histogram_with_registry,
    register_int_counter_vec_with_registry, register_int_counter_with_registry,
    register_int_gauge_with_registry,
};

/// All server metrics, registered with a single prometheus registry.
pub struct Metrics {
    pub registry: Registry,

    // Negotiate
    pub negotiate_requests_total: IntCounter,
    pub negotiate_paths_requested: HistogramVec,
    pub negotiate_paths_available: HistogramVec,

    // Narinfo serving
    pub narinfo_requests_total: IntCounterVec,

    // NAR downloads
    pub nar_downloads_total: IntCounter,
    pub nar_download_bytes_total: IntCounter,

    // Push
    pub push_narinfo_total: IntCounter,
    pub push_nar_total: IntCounter,
    pub push_nar_bytes_total: IntCounter,
    /// Failed NAR uploads by reason (`client_aborted`, `too_large`,
    /// `ingest_error`, `spool_error`).
    pub push_nar_failures_total: IntCounterVec,
    /// Time NAR uploads waited for an ingest slot.
    pub push_queue_wait_seconds: Histogram,
    /// NAR uploads currently waiting for an ingest slot.
    pub push_uploads_queued: IntGauge,

    // GC
    pub gc_runs_total: IntCounter,
    pub gc_paths_evicted_total: IntCounter,
    pub gc_bytes_freed_total: IntCounter,

    // Cache state
    pub cache_size_bytes: IntGauge,
    pub cache_paths_total: IntGauge,

    // CAS dedup
    pub cas_chunks_total: IntGauge,
    pub cas_chunks_bytes_total: IntGauge,
    pub cas_paths_total: IntGauge,
    pub cas_push_chunks_new: IntCounter,
    pub cas_push_chunks_existing: IntCounter,

    // HTTP request metrics
    pub http_requests_total: IntCounterVec,
    pub http_request_duration_seconds: HistogramVec,
}

impl Metrics {
    pub fn new() -> Self {
        let registry = Registry::new();

        let negotiate_requests_total = register_int_counter_with_registry!(
            "ekapkgs_negotiate_requests_total",
            "Total negotiate RPCs",
            registry
        )
        .expect("metric");

        let negotiate_paths_requested = register_histogram_vec_with_registry!(
            "ekapkgs_negotiate_paths_requested",
            "Paths in want set per negotiate request",
            &[],
            vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0],
            registry
        )
        .expect("metric");

        let negotiate_paths_available = register_histogram_vec_with_registry!(
            "ekapkgs_negotiate_paths_available",
            "Paths found per negotiate request",
            &[],
            vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0],
            registry
        )
        .expect("metric");

        let narinfo_requests_total = register_int_counter_vec_with_registry!(
            "ekapkgs_narinfo_requests_total",
            "GET narinfo requests",
            &["status"],
            registry
        )
        .expect("metric");

        let nar_downloads_total = register_int_counter_with_registry!(
            "ekapkgs_nar_downloads_total",
            "GET NAR requests",
            registry
        )
        .expect("metric");

        let nar_download_bytes_total = register_int_counter_with_registry!(
            "ekapkgs_nar_download_bytes_total",
            "NAR bytes served",
            registry
        )
        .expect("metric");

        let push_narinfo_total = register_int_counter_with_registry!(
            "ekapkgs_push_narinfo_total",
            "PUT narinfo requests",
            registry
        )
        .expect("metric");

        let push_nar_total = register_int_counter_with_registry!(
            "ekapkgs_push_nar_total",
            "PUT NAR requests",
            registry
        )
        .expect("metric");

        let push_nar_bytes_total = register_int_counter_with_registry!(
            "ekapkgs_push_nar_bytes_total",
            "NAR bytes received",
            registry
        )
        .expect("metric");

        let push_nar_failures_total = register_int_counter_vec_with_registry!(
            "ekapkgs_push_nar_failures_total",
            "Failed PUT NAR requests by reason",
            &["reason"],
            registry
        )
        .expect("metric");

        let push_queue_wait_seconds = register_histogram_with_registry!(
            HistogramOpts::new(
                "ekapkgs_push_queue_wait_seconds",
                "Time NAR uploads waited for an ingest slot",
            )
            .buckets(vec![
                0.01, 0.1, 1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0
            ]),
            registry
        )
        .expect("metric");

        let push_uploads_queued = register_int_gauge_with_registry!(
            "ekapkgs_push_uploads_queued",
            "NAR uploads waiting for an ingest slot",
            registry
        )
        .expect("metric");

        let gc_runs_total = register_int_counter_with_registry!(
            "ekapkgs_gc_runs_total",
            "GC invocations",
            registry
        )
        .expect("metric");

        let gc_paths_evicted_total = register_int_counter_with_registry!(
            "ekapkgs_gc_paths_evicted_total",
            "Paths evicted by GC",
            registry
        )
        .expect("metric");

        let gc_bytes_freed_total = register_int_counter_with_registry!(
            "ekapkgs_gc_bytes_freed_total",
            "Bytes freed by GC",
            registry
        )
        .expect("metric");

        let cache_size_bytes = register_int_gauge_with_registry!(
            "ekapkgs_cache_size_bytes",
            "Current cache size in bytes",
            registry
        )
        .expect("metric");

        let cache_paths_total = register_int_gauge_with_registry!(
            "ekapkgs_cache_paths_total",
            "Current number of paths in cache",
            registry
        )
        .expect("metric");

        let cas_chunks_total = register_int_gauge_with_registry!(
            "ekapkgs_cas_chunks_total",
            "Total chunks in CAS store",
            registry
        )
        .expect("metric");

        let cas_chunks_bytes_total = register_int_gauge_with_registry!(
            "ekapkgs_cas_chunks_bytes_total",
            "Total bytes in CAS chunk store",
            registry
        )
        .expect("metric");

        let cas_paths_total = register_int_gauge_with_registry!(
            "ekapkgs_cas_paths_total",
            "Total CAS paths stored",
            registry
        )
        .expect("metric");

        let cas_push_chunks_new = register_int_counter_with_registry!(
            "ekapkgs_cas_push_chunks_new",
            "New chunks stored on push",
            registry
        )
        .expect("metric");

        let cas_push_chunks_existing = register_int_counter_with_registry!(
            "ekapkgs_cas_push_chunks_existing",
            "Chunks already present on push (deduplicated)",
            registry
        )
        .expect("metric");

        let http_requests_total = register_int_counter_vec_with_registry!(
            "ekapkgs_http_requests_total",
            "Total HTTP requests by method, path, and status",
            &["method", "path", "status"],
            registry
        )
        .expect("metric");

        let http_request_duration_seconds = register_histogram_vec_with_registry!(
            HistogramOpts::new(
                "ekapkgs_http_request_duration_seconds",
                "HTTP request duration in seconds",
            )
            .buckets(vec![
                0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0,
            ]),
            &["method", "path", "status"],
            registry
        )
        .expect("metric");

        Self {
            registry,
            negotiate_requests_total,
            negotiate_paths_requested,
            negotiate_paths_available,
            narinfo_requests_total,
            nar_downloads_total,
            nar_download_bytes_total,
            push_narinfo_total,
            push_nar_total,
            push_nar_bytes_total,
            push_nar_failures_total,
            push_queue_wait_seconds,
            push_uploads_queued,
            gc_runs_total,
            gc_paths_evicted_total,
            gc_bytes_freed_total,
            cache_size_bytes,
            cache_paths_total,
            cas_chunks_total,
            cas_chunks_bytes_total,
            cas_paths_total,
            cas_push_chunks_new,
            cas_push_chunks_existing,
            http_requests_total,
            http_request_duration_seconds,
        }
    }

    /// Render all metrics in Prometheus text format.
    pub fn render(&self) -> String {
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        let mut buffer = Vec::new();
        encoder.encode(&metric_families, &mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}
