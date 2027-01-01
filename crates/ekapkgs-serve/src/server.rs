//! The `serve` subcommand: load config, build the storage backend and serve.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ekapkgs_protocol::ekapkgs::v1::cache_service_server::CacheServiceServer;
use tokio::sync::RwLock;

use crate::caches::{DeltaCache, NarInfoCache};
use crate::config::Config;
use crate::http::{RequestTimeouts, build_http_router};
use crate::signing::NarInfoSigner;
use crate::storage::StorageBackend;
use crate::systemd::{
    SHUTDOWN_DRAIN_TIMEOUT, notify_ready, serve_with_drain_deadline, shutdown_signal,
    spawn_startup_timeout_extender, spawn_watchdog, try_socket_activation, wait_for_shutdown,
};
use crate::{
    AppState, CHUNK_NEGOTIATE_PERMITS, Cli, DELTA_PERMITS, NAR_PERMITS, PUSH_PERMITS, api, config,
    gc, history, metrics, signing, storage, tokens,
};

pub(crate) async fn cmd_serve(cli: Cli) -> color_eyre::Result<()> {
    spawn_startup_timeout_extender();
    let bind_addr: String;
    let storage_backend: Arc<dyn StorageBackend>;
    let signer: NarInfoSigner;
    let cert_signer: Option<signing::CertSigner>;
    let mut extra_signers: Vec<signing::CertSigner> = Vec::new();
    let mut threshold: u32 = 0;
    let gc_tracker: Option<Arc<gc::GcTracker>>;
    let write_tokens: Arc<RwLock<Vec<String>>>;
    let compression_config: config::CompressionConfig;
    let tls_cert_path: Option<PathBuf>;
    let tls_key_path: Option<PathBuf>;
    let mut enable_metrics: bool = true;
    let mut request_timeout_secs: u64 = 30;
    let mut upload_timeout_secs: u64 = 3600;
    let mut upload_spool_max_size = config::DEFAULT_UPLOAD_SPOOL_MAX_SIZE.to_owned();
    let mut priority: u32 = 30;
    let mut store_dir: String = "/nix/store".to_owned();
    let token_store_path: PathBuf;
    let mut storage_root: Option<PathBuf> = None;
    let server_metrics = metrics::Metrics::new();

    let gc_metrics = gc::GcMetrics {
        runs_total: server_metrics.gc_runs_total.clone(),
        paths_evicted_total: server_metrics.gc_paths_evicted_total.clone(),
        bytes_freed_total: server_metrics.gc_bytes_freed_total.clone(),
        cache_size_bytes: server_metrics.cache_size_bytes.clone(),
        cache_paths_total: server_metrics.cache_paths_total.clone(),
    };

    if let Some(config_path) = &cli.config {
        let config = Config::load(config_path)?;
        tracing::info!("Loaded config from {}", config_path.display());
        let signing_key_file_path = cli
            .signing_key
            .as_ref()
            .unwrap_or(&config.signing.secret_key_file);
        bind_addr = cli.bind.unwrap_or(config.server.bind);
        warn_insecure_key_permissions(&config.signing.secret_key_file);
        signer = NarInfoSigner::from_file(signing_key_file_path)?;
        tracing::info!("Loaded signing key {}", signing_key_file_path.display());
        cert_signer = if let Some(ref cert_config) = config.signing.certificate {
            warn_insecure_key_permissions(&cert_config.private_key_file);
            Some(signing::CertSigner::from_files(
                &cert_config.cert_file,
                &cert_config.private_key_file,
            )?)
        } else {
            None
        };
        // Load additional certificate signers for threshold signing.
        for cert_config in &config.signing.certificates {
            warn_insecure_key_permissions(&cert_config.private_key_file);
            extra_signers.push(signing::CertSigner::from_files(
                &cert_config.cert_file,
                &cert_config.private_key_file,
            )?);
        }
        threshold = config.signing.threshold.unwrap_or(0);
        if cert_signer.is_some() || !extra_signers.is_empty() {
            tracing::info!(
                "Loaded {} signing certificates (threshold {threshold})",
                usize::from(cert_signer.is_some()) + extra_signers.len()
            );
        }
        storage_backend = match config.storage {
            config::StorageConfig::Filesystem { path, gc } => {
                let gc_t = if let Some(gc_raw) = gc {
                    let gc_config = parse_gc_config(&gc_raw)?;
                    Some(gc::init(&path, gc_config, Some(gc_metrics.clone()))?)
                } else {
                    None
                };
                gc_tracker = gc_t;
                tracing::info!("Using filesystem storage at {}", path.display());
                storage_root = Some(path.clone());
                Arc::new(storage::filesystem::FilesystemBackend::new(path))
            },
            config::StorageConfig::NixStore => {
                tracing::info!("Serving from the local nix store");
                gc_tracker = None;
                Arc::new(storage::nix_store::NixStoreBackend::new())
            },
            config::StorageConfig::S3 { .. } => {
                return Err(color_eyre::eyre::eyre!(
                    "the S3 storage backend is not supported; use the filesystem, nix-store or \
                     castore backend"
                ));
            },
            config::StorageConfig::Castore { path, gc } => {
                let chunk_config = storage::castore::ChunkCompressionConfig {
                    level: config.compression.chunk_level,
                    enabled: config.compression.compress_chunks,
                };
                let backend = Arc::new(storage::castore::CastoreBackend::new(
                    path.clone(),
                    chunk_config,
                    config.compression.compress_nars,
                )?);
                storage_root = Some(path);
                backend.spawn_warmup();
                backend.spawn_wal_maintenance();
                backend.spawn_integrity_check();
                backend.spawn_recovery();
                backend.spawn_backfill();
                tracing::info!("Started CAS background tasks");
                let gc_t = if let Some(gc_raw) = gc {
                    let gc_config = parse_gc_config(&gc_raw)?;
                    Some(gc::init_cas(
                        Arc::clone(&backend),
                        gc_config,
                        Some(gc_metrics.clone()),
                    ))
                } else {
                    None
                };
                gc_tracker = gc_t;
                backend
            },
        };
        // Load tokens: from token store + any legacy config tokens.
        token_store_path = tokens::default_store_path(Some(config_path));
        let token_store = tokens::TokenStore::load(&token_store_path)?;
        let mut all_tokens = token_store.write_tokens();
        if let Some(auth) = config.auth {
            all_tokens.extend(auth.write_tokens);
        }
        tracing::info!(
            "Loaded {} write tokens ({})",
            all_tokens.len(),
            token_store_path.display()
        );
        write_tokens = Arc::new(RwLock::new(all_tokens));
        compression_config = config.compression;
        tls_cert_path = config.server.tls_cert_path;
        tls_key_path = config.server.tls_key_path;
        enable_metrics = config.server.enable_metrics;
        request_timeout_secs = config.server.client_request_timeout_secs;
        upload_timeout_secs = config.server.upload_request_timeout_secs;
        upload_spool_max_size = config.server.upload_spool_max_size;
        priority = config.server.priority;
    } else {
        bind_addr = cli.bind.unwrap_or_else(|| "127.0.0.1:8080".to_owned());

        let signing_key = cli.signing_key.ok_or_else(|| {
            color_eyre::eyre::eyre!("either --config or --signing-key is required")
        })?;
        signer = NarInfoSigner::from_file(&signing_key)?;
        cert_signer = None;
        gc_tracker = None;

        // Load tokens from default location.
        token_store_path = tokens::default_store_path(cli.config.as_deref());
        let token_store = tokens::TokenStore::load(&token_store_path)?;
        let all_tokens = token_store.write_tokens();
        write_tokens = Arc::new(RwLock::new(all_tokens));

        compression_config = config::CompressionConfig::default();
        tls_cert_path = None;
        tls_key_path = None;

        let storage_str = cli.storage.unwrap_or_else(|| "nix-store".to_owned());
        storage_backend = if storage_str == "nix-store" {
            Arc::new(storage::nix_store::NixStoreBackend::new())
        } else {
            let p = PathBuf::from(&storage_str);
            storage_root = Some(p.clone());
            Arc::new(storage::filesystem::FilesystemBackend::new(p))
        };
    }

    // Environment variable overlays.
    if let Ok(nix_store) = std::env::var("NIX_STORE_DIR") {
        store_dir = nix_store;
    }

    let admin_token = std::env::var("EKAPKGS_ADMIN_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());

    // Spawn the hourly cache-history snapshot loop if we have writable storage.
    let history_db_path = storage_root
        .as_ref()
        .map(|root| root.join("cache_history.db"));

    let upload_queue = Arc::new(new_upload_queue(
        storage_root.as_deref(),
        &upload_spool_max_size,
    )?);

    let state = Arc::new(AppState {
        storage: storage_backend,
        signer,
        cert_signer,
        cert_signers: extra_signers,
        signing_threshold: threshold,
        gc_tracker,
        write_tokens,
        admin_token,
        token_store_path,
        delta_cache: DeltaCache::new(),
        narinfo_cache: NarInfoCache::new(),
        metrics: server_metrics,
        priority,
        store_dir,
        // Allow a limited number of concurrent NAR-serving operations.
        // Each may hold a full NAR in memory; 8 concurrent × ~200 MiB
        // average ≈ 1.6 GiB worst-case from NAR serving alone.
        nar_semaphore: Arc::new(tokio::sync::Semaphore::new(NAR_PERMITS)),
        // Limit concurrent NAR upload ingestion. Each upload holds the
        // full NAR body plus chunk compression buffers; 4 concurrent
        // uploads cap push memory at ~4 × 200 MiB typical.
        push_semaphore: Arc::new(tokio::sync::Semaphore::new(PUSH_PERMITS)),
        upload_queue,
        delta_semaphore: Arc::new(tokio::sync::Semaphore::new(DELTA_PERMITS)),
        chunk_negotiate_semaphore: Arc::new(tokio::sync::Semaphore::new(CHUNK_NEGOTIATE_PERMITS)),
        // Narinfo writes are small but serialize on the castore write lock.
        // Bound the waiters so they cannot fill the blocking pool.
        narinfo_write_semaphore: Arc::new(tokio::sync::Semaphore::new(16)),
        history_db_path: history_db_path.clone(),
    });

    if let Some(root) = &storage_root {
        let path = history::spawn_history_loop(Arc::clone(&state), root);
        tracing::info!("Recording hourly cache history to {}", path.display());
    }

    // Validate TLS config consistency.
    let use_tls = match (&tls_cert_path, &tls_key_path) {
        (Some(_), Some(_)) => true,
        (None, None) => false,
        _ => {
            return Err(color_eyre::eyre::eyre!(
                "both tls_cert_path and tls_key_path must be set, or neither"
            ));
        },
    };

    let is_unix = bind_addr.starts_with("unix:");
    if use_tls && is_unix {
        return Err(color_eyre::eyre::eyre!(
            "TLS is not compatible with Unix socket binding"
        ));
    }

    // Warn on insecure key file permissions.
    if let Some(ref key_path) = tls_key_path {
        warn_insecure_key_permissions(key_path);
    }

    let grpc_service = CacheServiceServer::new(api::negotiate::NegotiateService {
        state: Arc::clone(&state),
    })
    .max_decoding_message_size(64 * 1024 * 1024)
    .max_encoding_message_size(64 * 1024 * 1024);

    let timeouts = RequestTimeouts {
        request: std::time::Duration::from_secs(request_timeout_secs),
        upload: std::time::Duration::from_secs(upload_timeout_secs),
    };
    let app = build_http_router(
        Arc::clone(&state),
        compression_config,
        enable_metrics,
        timeouts,
    )
    // Route every CacheService method to tonic, so new RPCs work without
    // touching the router. Unknown methods get a proper gRPC Unimplemented.
    .route_service("/ekapkgs.v1.CacheService/{*method}", grpc_service);

    // Check for systemd socket activation.
    let inherited_listener = try_socket_activation()?;

    // Without this, SIGTERM from `systemctl stop` kills the process before
    // `on_shutdown` runs, so every restart looks like a crash and triggers the
    // integrity check.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    if let Some(listener) = inherited_listener {
        tracing::info!("Using systemd socket activation");
        notify_ready();
        spawn_watchdog();
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx.clone()));
        serve_with_drain_deadline(serve, shutdown_rx).await?;
    } else if is_unix {
        let socket_path = bind_addr.strip_prefix("unix:").unwrap();
        // Remove stale socket file.
        let _ = tokio::fs::remove_file(socket_path).await;
        let listener = tokio::net::UnixListener::bind(socket_path)?;
        // Restrict socket to owner and group.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o660)).await?;
        }
        tracing::info!("Listening on unix:{socket_path} (gRPC + HTTP)");
        notify_ready();
        spawn_watchdog();
        let serve = axum::serve(listener, app.into_make_service())
            .with_graceful_shutdown(wait_for_shutdown(shutdown_rx.clone()));
        serve_with_drain_deadline(serve, shutdown_rx).await?;
    } else if use_tls {
        let cert_path = tls_cert_path.unwrap();
        let key_path = tls_key_path.unwrap();
        let addr: SocketAddr = bind_addr.parse()?;

        let rustls_config =
            axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path).await?;

        tracing::info!("Listening on {addr} with TLS (gRPC + HTTP)");
        notify_ready();
        spawn_watchdog();
        let handle = axum_server::Handle::new();
        {
            let handle = handle.clone();
            let rx = shutdown_rx.clone();
            tokio::spawn(async move {
                wait_for_shutdown(rx).await;
                handle.graceful_shutdown(Some(SHUTDOWN_DRAIN_TIMEOUT));
            });
        }
        let serve = axum_server::bind_rustls(addr, rustls_config)
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>());
        serve_with_drain_deadline(serve, shutdown_rx).await?;
    } else {
        let addr: SocketAddr = bind_addr.parse()?;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        tracing::info!("Listening on {local_addr} (gRPC + HTTP)");
        // Write port to file for test harness discovery (avoids TOCTOU race).
        if let Ok(path) = std::env::var("EKAPKGS_PORT_FILE") {
            let _ = tokio::fs::write(&path, local_addr.port().to_string()).await;
        }
        notify_ready();
        spawn_watchdog();
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_shutdown(shutdown_rx.clone()));
        serve_with_drain_deadline(serve, shutdown_rx).await?;
    };

    // Mark the storage backend for clean shutdown so the next startup can
    // skip expensive integrity checks.
    state.storage.on_shutdown();

    Ok(())
}

/// The upload queue, spooling to `{storage_root}/spool` (or the temp
/// directory when there's no storage directory).
fn new_upload_queue(
    storage_root: Option<&std::path::Path>,
    spool_max_size: &str,
) -> color_eyre::Result<api::upload::UploadQueue> {
    use color_eyre::eyre::WrapErr;

    let limit =
        gc::parse_byte_size(spool_max_size).wrap_err("invalid server.upload_spool_max_size")?;
    let dir = storage_root.map_or_else(std::env::temp_dir, |root| root.join("spool"));
    if limit > 0 {
        std::fs::create_dir_all(&dir)
            .wrap_err_with(|| format!("creating upload spool directory {}", dir.display()))?;
        tracing::info!(
            "Queued uploads spool up to {} to {}",
            ekapkgs_ui::format::format_bytes(limit),
            dir.display()
        );
    } else {
        tracing::info!("Upload spooling disabled: queued uploads wait unread");
    }
    Ok(api::upload::UploadQueue::new(dir, limit))
}

/// Turn a `[storage.gc]` section into GC limits and log them. `target_size`
/// defaults to 80% of `max_size`.
fn parse_gc_config(gc_raw: &config::GcRawConfig) -> color_eyre::Result<gc::GcConfig> {
    let max_size = gc::parse_byte_size(&gc_raw.max_size)?;
    let target_size = gc_raw
        .target_size
        .as_deref()
        .map(gc::parse_byte_size)
        .transpose()?
        .unwrap_or(max_size * 4 / 5); // 80% default
    let gc_config = gc::GcConfig {
        max_size,
        target_size,
        gc_interval: std::time::Duration::from_secs(gc_raw.gc_interval_secs),
    };
    log_gc_config(&gc_config);
    Ok(gc_config)
}

fn log_gc_config(config: &gc::GcConfig) {
    let fb = ekapkgs_ui::format::format_bytes;
    tracing::info!(
        "GC enabled: max size {}, target {}, every {:?}",
        fb(config.max_size),
        fb(config.target_size),
        config.gc_interval
    );
}

/// Warn if a key file has world/group-readable permissions.
#[cfg(unix)]
fn warn_insecure_key_permissions(path: &std::path::Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.mode() & 0o077 != 0 {
            tracing::warn!(
                "Key file {:?} has insecure permissions (mode {:o}). Consider chmod 600.",
                path,
                meta.mode() & 0o777
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_insecure_key_permissions(_path: &std::path::Path) {}
