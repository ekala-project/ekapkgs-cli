mod api;
mod compression;
mod config;
mod gc;
mod history;
mod http_metrics;
mod memstats;
pub mod metrics;
mod signing;
mod storage;
mod tokens;

/// jemalloc returns freed memory to the kernel, where glibc malloc kept
/// gigabytes of freed upload buffers resident indefinitely. It replaces
/// `malloc` for the whole process, so SQLite and zstd use it too.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Default cap on tokio worker threads. Heavy work runs on the blocking
/// pool, so one async worker per core (128 on large hosts) only spreads
/// allocations over more thread caches. `TOKIO_WORKER_THREADS` overrides it.
const MAX_WORKER_THREADS: usize = 16;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use clap::{Parser, Subcommand};
use config::Config;
use ekapkgs_protocol::ekapkgs::v1::cache_service_server::CacheServiceServer;
use signing::NarInfoSigner;
use storage::StorageBackend;
use tokio::sync::RwLock;

#[derive(Parser)]
#[command(name = "ekapkgs-serve", about = "ekapkgs binary cache server")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Path to config file.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Bind address (overrides config).
    #[arg(short, long, global = true)]
    bind: Option<String>,

    /// Storage backend: "nix-store" or path to cache directory.
    #[arg(short, long, global = true)]
    storage: Option<String>,

    /// Path to nix signing key file.
    #[arg(long, global = true)]
    signing_key: Option<PathBuf>,

    #[command(flatten)]
    verbose: clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>,
}

fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() / 4)
        .unwrap_or(1)
        .max(1)
}

#[derive(Subcommand)]
enum Command {
    /// Start the binary cache server (default).
    Serve,

    /// Generate a new root CA keypair for certificate-based signing.
    GenerateCa {
        /// Name for the CA (e.g., "ekapkgs-root-ca-1").
        name: String,
        /// Output directory for the keypair files.
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
    },

    /// Manage API tokens for cache access.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },

    /// Recompress chunks to the current target level (zstd 3).
    ///
    /// Migrates chunks stored at other compression levels (e.g. 1 or 9
    /// from the old two-tier scheme) to the current default level.
    CompressChunks {
        /// Path to the castore root directory.
        path: PathBuf,

        /// Number of parallel compression workers.
        #[arg(short = 'j', long, default_value_t = default_jobs())]
        jobs: usize,

        /// Only print what would be done, don't modify anything.
        #[arg(long)]
        dry_run: bool,
    },

    /// Issue a signing certificate signed by a CA.
    IssueCert {
        /// Name for the certificate (e.g., "cache.example.org-2025").
        name: String,
        /// Path to the CA secret key file.
        #[arg(long)]
        ca_key: PathBuf,
        /// Name of the CA (must match the CA key name).
        #[arg(long)]
        ca_name: String,
        /// Validity duration in days.
        #[arg(long, default_value = "365")]
        days: u64,
        /// Output directory for the certificate and key files.
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a new API token.
    Create {
        /// Human-readable name for the token (e.g., "ci-main", "jon-laptop").
        name: String,
        /// Create a read-only token (no push permission).
        #[arg(long)]
        read_only: bool,
    },

    /// List all tokens.
    List,

    /// Revoke a token by name.
    Revoke {
        /// Name of the token to revoke.
        name: String,
    },
}

pub struct AppState {
    pub storage: Box<dyn StorageBackend>,
    pub signer: NarInfoSigner,
    pub cert_signer: Option<signing::CertSigner>,
    /// Additional certificate signers for threshold signing.
    pub cert_signers: Vec<signing::CertSigner>,
    /// Threshold: require this many valid cert signatures. 0 = no threshold.
    pub signing_threshold: u32,
    pub gc_tracker: Option<Arc<gc::GcTracker>>,
    pub write_tokens: Arc<RwLock<Vec<String>>>,
    /// Admin token for minting push tokens via POST /api/v1/tokens.
    pub admin_token: Option<String>,
    /// Path to token store file for persisting minted tokens.
    pub token_store_path: PathBuf,
    pub delta_cache: DeltaCache,
    pub narinfo_cache: NarInfoCache,
    pub metrics: metrics::Metrics,
    /// Cache priority advertised in nix-cache-info.
    pub priority: u32,
    /// Virtual store directory advertised to clients.
    pub store_dir: String,
    /// Semaphore limiting concurrent NAR serves (HTTP downloads and gRPC
    /// streaming). Serves are streamed, so each holds a few buffers.
    pub nar_semaphore: Arc<tokio::sync::Semaphore>,
    /// Semaphore limiting concurrent NAR upload ingestion. Uploads are
    /// streamed into the store, so each holds a few body frames and one
    /// chunk at a time; the bound mostly limits disk and CPU contention.
    pub push_semaphore: Arc<tokio::sync::Semaphore>,
    /// NAR uploads waiting for `push_semaphore`, whose bodies are spooled to
    /// disk meanwhile so the client's connection doesn't stall.
    pub upload_queue: Arc<api::upload::UploadQueue>,
    /// Semaphore limiting concurrent delta computations across all
    /// negotiate requests. Each loads two NARs of up to 64 MiB.
    pub delta_semaphore: Arc<tokio::sync::Semaphore>,
    /// Semaphore limiting concurrent `NegotiateChunks` requests. Each can
    /// build a set of up to 500K chunk digests and a response of up to
    /// 64 MiB.
    pub chunk_negotiate_semaphore: Arc<tokio::sync::Semaphore>,
    /// Semaphore limiting concurrent narinfo uploads waiting on the storage
    /// write lock. Each waiter occupies a blocking-pool thread; without a
    /// bound, a burst of pushes can fill the pool behind one long NAR ingest.
    pub narinfo_write_semaphore: Arc<tokio::sync::Semaphore>,
    /// Path to the history snapshot database (None when no writable storage).
    pub history_db_path: Option<PathBuf>,
}

/// Concurrent NAR-serving operations (`AppState::nar_semaphore`).
pub const NAR_PERMITS: usize = 8;

/// Concurrent NAR uploads (`AppState::push_semaphore`).
pub const PUSH_PERMITS: usize = 4;

/// Concurrent delta computations (`AppState::delta_semaphore`). Each holds
/// up to two 64 MiB NARs plus the zstd dictionary and output.
pub const DELTA_PERMITS: usize = 4;

/// Concurrent `NegotiateChunks` requests (`AppState::chunk_negotiate_semaphore`).
pub const CHUNK_NEGOTIATE_PERMITS: usize = 8;

/// Cache for computed delta NARs, keyed by (base_hash, target_hash).
///
/// Populated during negotiate when the server finds a suitable delta candidate,
/// consumed by the delta HTTP endpoint and StreamNars handler.
///
/// Uses a `HashMap` for O(1) lookups by key and a secondary `HashMap`
/// index by target hash for `get_for_target`. A `VecDeque` of keys
/// maintains insertion order for LRU eviction.
///
/// Capped at 64 MiB total. When the cap is exceeded, the oldest entries
/// are evicted until usage drops below the limit.
pub struct DeltaCache {
    inner: std::sync::Mutex<DeltaCacheInner>,
}

struct DeltaCacheInner {
    /// Primary lookup: (base_hash, target_hash) -> delta bytes.
    /// `Arc<[u8]>` avoids full copies on cache reads.
    map: std::collections::HashMap<(String, String), Arc<[u8]>>,
    /// Secondary index: target_hash -> (base_hash, target_hash) for
    /// `get_for_target` O(1) lookups.
    by_target: std::collections::HashMap<String, (String, String)>,
    /// Insertion order (oldest first) for LRU eviction.
    order: std::collections::VecDeque<(String, String)>,
    total_bytes: usize,
}

/// Maximum total bytes stored in the delta cache.
pub const DELTA_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Maximum size of a single delta entry (16 MiB). Deltas larger than this
/// are not worth caching — they consume disproportionate memory for
/// marginal transfer savings.
const DELTA_ENTRY_MAX_BYTES: usize = 16 * 1024 * 1024;

impl DeltaCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(DeltaCacheInner {
                map: std::collections::HashMap::new(),
                by_target: std::collections::HashMap::new(),
                order: std::collections::VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    pub fn insert(&self, base_hash: String, target_hash: String, delta: Vec<u8>) {
        let delta_len = delta.len();

        // Reject oversized entries that would waste cache space.
        if delta_len > DELTA_ENTRY_MAX_BYTES {
            return;
        }

        let delta: Arc<[u8]> = delta.into();
        let mut inner = self.inner.lock().expect("delta cache lock");

        // Remove existing entry for this key if present.
        let key = (base_hash, target_hash);
        if let Some(old) = inner.map.remove(&key) {
            inner.total_bytes -= old.len();
            inner.by_target.remove(&key.1);
            // O(n) scan of deque — only runs when replacing an existing key,
            // which is rare compared to fresh inserts.
            inner.order.retain(|k| k != &key);
        }

        // Evict oldest entries until we have room.
        while inner.total_bytes + delta_len > DELTA_CACHE_MAX_BYTES {
            let Some(evict_key) = inner.order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.map.remove(&evict_key) {
                inner.total_bytes -= evicted.len();
                inner.by_target.remove(&evict_key.1);
            }
        }

        inner.total_bytes += delta_len;
        inner.by_target.insert(key.1.clone(), key.clone());
        inner.order.push_back(key.clone());
        inner.map.insert(key, delta);
    }

    /// `(entries, bytes of delta data)` currently cached.
    pub fn usage(&self) -> (u64, u64) {
        let inner = self.inner.lock().expect("delta cache lock");
        (inner.map.len() as u64, inner.total_bytes as u64)
    }

    pub fn get(&self, base_hash: &str, target_hash: &str) -> Option<Arc<[u8]>> {
        let inner = self.inner.lock().expect("delta cache lock");
        let key = (base_hash.to_owned(), target_hash.to_owned());
        inner.map.get(&key).map(Arc::clone)
    }

    /// Find any cached delta targeting the given hash.
    pub fn get_for_target(&self, target_hash: &str) -> Option<Arc<[u8]>> {
        let inner = self.inner.lock().expect("delta cache lock");
        let key = inner.by_target.get(target_hash)?;
        inner.map.get(key).map(Arc::clone)
    }
}

impl Default for DeltaCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Cache for signed narinfo text, keyed by store path hash.
///
/// After the first request for a given hash, the fully signed narinfo
/// text is stored here so subsequent requests skip re-serialization
/// and re-signing. Bounded by entry count.
pub struct NarInfoCache {
    inner: std::sync::Mutex<NarInfoCacheInner>,
}

struct NarInfoCacheInner {
    map: std::collections::HashMap<String, Arc<str>>,
    order: std::collections::VecDeque<String>,
    capacity: usize,
}

pub const NARINFO_CACHE_CAPACITY: usize = 8192;

impl NarInfoCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(NarInfoCacheInner {
                map: std::collections::HashMap::with_capacity(NARINFO_CACHE_CAPACITY),
                order: std::collections::VecDeque::with_capacity(NARINFO_CACHE_CAPACITY),
                capacity: NARINFO_CACHE_CAPACITY,
            }),
        }
    }

    /// `(entries, approximate bytes of keys and text)` currently cached.
    pub fn usage(&self) -> (u64, u64) {
        let Ok(inner) = self.inner.lock() else {
            return (0, 0);
        };
        // Keys appear in both the map and the LRU order.
        let bytes: usize = inner.map.iter().map(|(k, v)| 2 * k.len() + v.len()).sum();
        (inner.map.len() as u64, bytes as u64)
    }

    pub fn get(&self, hash: &str) -> Option<Arc<str>> {
        let inner = self.inner.lock().ok()?;
        inner.map.get(hash).map(Arc::clone)
    }

    pub fn insert(&self, hash: String, text: Arc<str>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.map.contains_key(&hash) {
            return;
        }
        if inner.map.len() >= inner.capacity {
            if let Some(evicted) = inner.order.pop_front() {
                inner.map.remove(&evicted);
            }
        }
        inner.order.push_back(hash.clone());
        inner.map.insert(hash, text);
    }
}

impl Default for NarInfoCache {
    fn default() -> Self {
        Self::new()
    }
}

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
struct RequestTimeouts {
    /// Every request except uploads.
    request: std::time::Duration,
    /// Uploads (every PUT). A NAR upload waits for an ingest slot, then
    /// transfers and ingests the body, which for a large NAR takes minutes.
    /// A narinfo write waits for the store's write lock and isn't cancelled
    /// by the timeout, so under the general budget a 408 reported writes that
    /// went on to succeed.
    upload: std::time::Duration,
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

fn build_http_router(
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

fn main() -> color_eyre::Result<()> {
    enable_allocator_background_threads();
    // rustls can't choose a crypto provider when more than one is compiled
    // in, as in a workspace build where the client brings in ring, and the
    // TLS listener then panics. Fails only if one is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        runtime.worker_threads(cores.min(MAX_WORKER_THREADS));
    }
    runtime.build()?.block_on(async_main())
}

/// Turn on jemalloc's background purge threads. Without them, freed pages
/// are only returned to the kernel when something allocates, so an idle
/// server keeps its peak memory resident.
fn enable_allocator_background_threads() {
    #[cfg(not(target_env = "msvc"))]
    if let Err(e) = tikv_jemalloc_ctl::background_thread::write(true) {
        eprintln!("warning: could not enable jemalloc background threads: {e}");
    }
}

async fn async_main() -> color_eyre::Result<()> {
    color_eyre::install()?;
    let mut cli = Cli::parse();
    ekapkgs_ui::logging::init(&cli.verbose);

    let command = cli.command.take().unwrap_or(Command::Serve);
    match command {
        Command::GenerateCa { name, output } => cmd_generate_ca(&name, &output),
        Command::IssueCert {
            name,
            ca_key,
            ca_name,
            days,
            output,
        } => cmd_issue_cert(&name, &ca_key, &ca_name, days, &output),
        Command::Token { command } => cmd_token(command, cli.config.as_deref()),
        Command::CompressChunks {
            path,
            jobs,
            dry_run,
        } => cmd_compress_chunks(&path, jobs, dry_run),
        Command::Serve => cmd_serve(cli).await,
    }
}

fn cmd_generate_ca(name: &str, output: &std::path::Path) -> color_eyre::Result<()> {
    use data_encoding::BASE64;
    use ekapkgs_protocol::signing::generate_keypair;

    let (secret, public) = generate_keypair();

    let secret_path = output.join(format!("{name}.sec"));
    let public_path = output.join(format!("{name}.pub"));

    let secret_b64 = BASE64.encode(secret.as_bytes());
    let public_b64 = BASE64.encode(public.as_bytes());

    tokens::write_secret_file(&secret_path, format!("{name}:{secret_b64}\n").as_bytes())?;
    std::fs::write(&public_path, format!("{name}:{public_b64}\n"))?;

    tracing::info!("CA keypair generated:");
    tracing::info!("  Secret: {}", secret_path.display());
    tracing::info!("  Public: {}", public_path.display());
    tracing::info!("  Trust root: {name}:{public_b64}");

    Ok(())
}

fn cmd_issue_cert(
    name: &str,
    ca_key_path: &std::path::Path,
    ca_name: &str,
    days: u64,
    output: &std::path::Path,
) -> color_eyre::Result<()> {
    use data_encoding::BASE64;
    use ed25519_dalek::SigningKey;
    use ekapkgs_protocol::signing::{generate_keypair, issue_certificate};

    // Load CA secret key.
    let ca_key_contents = std::fs::read_to_string(ca_key_path)?.trim().to_owned();
    let (_ca_key_name, ca_key_b64) = ca_key_contents
        .split_once(':')
        .ok_or_else(|| color_eyre::eyre::eyre!("invalid CA key format"))?;
    let ca_key_bytes = BASE64.decode(ca_key_b64.as_bytes())?;
    let ca_secret: [u8; 32] = ca_key_bytes[..32].try_into()?;
    let ca_signing_key = SigningKey::from_bytes(&ca_secret);

    // Generate a new signing keypair for the certificate.
    let (cert_secret, cert_public) = generate_keypair();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let not_after = now + days * 86400;

    let cert = issue_certificate(&ca_signing_key, ca_name, name, &cert_public, now, not_after);

    // Write certificate as JSON.
    let cert_path = output.join(format!("{name}.cert.json"));
    let cert_json = serde_json::to_string_pretty(&CertFile {
        name: cert.name.clone(),
        public_key: BASE64.encode(&cert.public_key),
        not_before: cert.not_before,
        not_after: cert.not_after,
        issuer: cert.issuer.clone(),
        issuer_signature: BASE64.encode(&cert.issuer_signature),
    })?;
    std::fs::write(&cert_path, &cert_json)?;

    // Write the signing secret key with restrictive permissions.
    let key_path = output.join(format!("{name}.key"));
    let key_b64 = BASE64.encode(cert_secret.as_bytes());
    tokens::write_secret_file(&key_path, format!("{name}:{key_b64}\n").as_bytes())?;

    tracing::info!("Signing certificate issued:");
    tracing::info!("  Certificate: {}", cert_path.display());
    tracing::info!("  Private key: {}", key_path.display());
    tracing::info!("  Valid for: {days} days");

    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CertFile {
    name: String,
    public_key: String,
    not_before: u64,
    not_after: u64,
    issuer: String,
    issuer_signature: String,
}

fn cmd_token(
    command: TokenCommand,
    config_path: Option<&std::path::Path>,
) -> color_eyre::Result<()> {
    let store_path = tokens::default_store_path(config_path);

    match command {
        TokenCommand::Create { name, read_only } => {
            let mut store = tokens::TokenStore::load(&store_path)?;

            let permissions = tokens::Permissions {
                read: true,
                write: !read_only,
            };

            let token_value = store.create(&name, permissions)?;
            store.save(&store_path)?;

            // Print the token — this is the only time it's shown in full.
            println!("{token_value}");
            tracing::info!(
                "Token '{name}' created ({})",
                if read_only { "read-only" } else { "read+write" }
            );

            Ok(())
        },

        TokenCommand::List => {
            let store = tokens::TokenStore::load(&store_path)?;

            if store.tokens.is_empty() {
                tracing::info!("No tokens configured");
                return Ok(());
            }

            for token in &store.tokens {
                let perms = if token.permissions.write {
                    "read+write"
                } else {
                    "read-only"
                };
                let preview = &token.token[..std::cmp::min(12, token.token.len())];
                tracing::info!(
                    "{} — {perms} — {preview}... — created {}",
                    token.name,
                    format_timestamp(token.created_at),
                );
            }

            Ok(())
        },

        TokenCommand::Revoke { name } => {
            let mut store = tokens::TokenStore::load(&store_path)?;

            if store.revoke(&name) {
                store.save(&store_path)?;
                tracing::info!("Token '{name}' revoked");
            } else {
                tracing::warn!("No token named '{name}' found");
            }

            Ok(())
        },
    }
}

fn format_timestamp(unix: u64) -> String {
    // Simple ISO-ish date without pulling in chrono.
    let secs_per_day = 86400u64;
    let days_since_epoch = unix / secs_per_day;
    // Approximate — good enough for display.
    let year = 1970 + days_since_epoch / 365;
    let remaining = days_since_epoch % 365;
    let month = remaining / 30 + 1;
    let day = remaining % 30 + 1;
    format!("{year}-{month:02}-{day:02}")
}

fn cmd_compress_chunks(
    path: &std::path::Path,
    jobs: usize,
    dry_run: bool,
) -> color_eyre::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rusqlite::{Connection, params};

    let db_path = path.join("castore.db");
    if !db_path.exists() {
        return Err(color_eyre::eyre::eyre!(
            "castore.db not found at {}",
            db_path.display()
        ));
    }

    let conn = Connection::open(&db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA busy_timeout=5000;",
    )?;

    // Schema migrations happen in the server; don't touch an old database.
    storage::castore::require_current_schema(&conn)?;

    const TARGET_LEVEL: i32 = 3;

    // Count total work: chunks at any level other than the target.
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE zstd_level IS NOT NULL AND zstd_level != ?1",
        params![TARGET_LEVEL],
        |row| row.get(0),
    )?;

    if total == 0 {
        tracing::info!("All chunks already at target compression level");
        return Ok(());
    }

    tracing::info!(
        "{total} chunks to recompress with {jobs} workers{}",
        if dry_run { " (dry run)" } else { "" }
    );

    let mut stmt = conn.prepare(
        "SELECT digest, size FROM chunks WHERE zstd_level IS NOT NULL AND zstd_level != ?1 ORDER \
         BY size DESC",
    )?;
    let chunks: Vec<([u8; 32], i64)> = stmt
        .query_map(params![TARGET_LEVEL], |row| {
            let digest: Vec<u8> = row.get(0)?;
            let size: i64 = row.get(1)?;
            Ok((digest, size))
        })?
        .filter_map(|r| {
            let (dv, sz) = r.ok()?;
            let d: [u8; 32] = dv.as_slice().try_into().ok()?;
            Some((d, sz))
        })
        .collect();
    drop(stmt);

    // Result of processing a single chunk (sent from workers to main thread).
    enum ChunkResult {
        /// Chunk recompressed at the target level and written to temp file.
        Recompressed {
            digest: [u8; 32],
            temp_path: std::path::PathBuf,
            final_path: std::path::PathBuf,
            new_size: u64,
            old_size: u64,
        },
        /// Target level was not smaller — mark at target level anyway.
        AlreadyOptimal { digest: [u8; 32], size: u64 },
        /// Chunk file was missing or errored — skip.
        Skipped,
    }

    let recompressed_count = AtomicU64::new(0);
    let optimal_count = AtomicU64::new(0);
    let bytes_saved = AtomicU64::new(0);
    let bytes_processed = AtomicU64::new(0);
    let processed = AtomicU64::new(0);

    let chunk_path_fn = |digest: &[u8; 32]| -> std::path::PathBuf {
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let prefix = &hex[..4.min(hex.len())];
        path.join("chunks")
            .join(prefix)
            .join(format!("{hex}.chunk"))
    };

    // Process chunks in batches. Workers do I/O and compression in parallel,
    // then the main thread flushes DB updates in a single transaction per batch.
    const BATCH_SIZE: usize = 1000;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build()
        .map_err(|e| color_eyre::eyre::eyre!("failed to create thread pool: {e}"))?;

    for batch in chunks.chunks(BATCH_SIZE) {
        // Workers: decompress and recompress at the target level.
        let results: Vec<ChunkResult> = pool.install(|| {
            use rayon::prelude::*;
            batch
                .par_iter()
                .map(|(digest, _size)| {
                    let file_path = chunk_path_fn(digest);

                    if !file_path.exists() {
                        return ChunkResult::Skipped;
                    }

                    let Ok(compressed_old) = std::fs::read(&file_path) else {
                        return ChunkResult::Skipped;
                    };
                    let old_size = compressed_old.len() as u64;

                    let Ok(raw) = zstd::bulk::decompress(&compressed_old, 256 * 1024 * 2) else {
                        return ChunkResult::Skipped;
                    };

                    let Ok(compressed_new) = zstd::bulk::compress(&raw, TARGET_LEVEL) else {
                        return ChunkResult::Skipped;
                    };

                    let new_size = compressed_new.len() as u64;
                    if new_size < old_size {
                        if dry_run {
                            return ChunkResult::Recompressed {
                                digest: *digest,
                                temp_path: std::path::PathBuf::new(),
                                final_path: file_path,
                                new_size,
                                old_size,
                            };
                        }
                        let Some(parent) = file_path.parent() else {
                            return ChunkResult::Skipped;
                        };
                        let tmp = match tempfile::NamedTempFile::new_in(parent) {
                            Ok(mut t) => {
                                if t.write_all(&compressed_new).is_err() {
                                    return ChunkResult::Skipped;
                                }
                                t
                            },
                            Err(_) => return ChunkResult::Skipped,
                        };
                        let temp_path = tmp.into_temp_path().to_path_buf();
                        ChunkResult::Recompressed {
                            digest: *digest,
                            temp_path,
                            final_path: file_path,
                            new_size,
                            old_size,
                        }
                    } else {
                        ChunkResult::AlreadyOptimal {
                            digest: *digest,
                            size: old_size,
                        }
                    }
                })
                .collect()
        });

        // Main thread: flush DB updates in a single transaction.
        if !dry_run {
            let tx = conn.unchecked_transaction()?;
            for result in &results {
                match result {
                    ChunkResult::Recompressed {
                        digest, new_size, ..
                    } => {
                        tx.execute(
                            "UPDATE chunks SET zstd_level = ?3, disk_size = ?1 WHERE digest = ?2",
                            params![*new_size as i64, digest.as_slice(), TARGET_LEVEL],
                        )?;
                    },
                    ChunkResult::AlreadyOptimal { digest, size } => {
                        tx.execute(
                            "UPDATE chunks SET zstd_level = ?3, disk_size = ?1 WHERE digest = ?2",
                            params![*size as i64, digest.as_slice(), TARGET_LEVEL],
                        )?;
                    },
                    ChunkResult::Skipped => {},
                }
            }
            tx.commit()?;
        }

        // After DB commit: finalize file operations.
        for result in &results {
            match result {
                ChunkResult::Recompressed {
                    temp_path,
                    final_path,
                    new_size,
                    old_size,
                    ..
                } => {
                    if !dry_run {
                        let _ = std::fs::rename(temp_path, final_path);
                    }
                    let saved = old_size - new_size;
                    recompressed_count.fetch_add(1, Ordering::Relaxed);
                    bytes_saved.fetch_add(saved, Ordering::Relaxed);
                    bytes_processed.fetch_add(*old_size, Ordering::Relaxed);
                },
                ChunkResult::AlreadyOptimal { size, .. } => {
                    optimal_count.fetch_add(1, Ordering::Relaxed);
                    bytes_processed.fetch_add(*size, Ordering::Relaxed);
                },
                ChunkResult::Skipped => {},
            }
            processed.fetch_add(1, Ordering::Relaxed);
        }

        let p = processed.load(Ordering::Relaxed);
        let bp = bytes_processed.load(Ordering::Relaxed);
        let bs = bytes_saved.load(Ordering::Relaxed);
        if p % 10_000 < BATCH_SIZE as u64 {
            let ratio = if bp > 0 {
                (bs as f64 / bp as f64) * 100.0
            } else {
                0.0
            };
            tracing::info!(
                "Progress: {p}/{total} — {} processed, {} saved ({ratio:.1}%)",
                gc::format_bytes(bp),
                gc::format_bytes(bs),
            );
        }
    }

    let bp = bytes_processed.load(Ordering::Relaxed);
    let bs = bytes_saved.load(Ordering::Relaxed);
    let ratio = if bp > 0 {
        (bs as f64 / bp as f64) * 100.0
    } else {
        0.0
    };
    tracing::info!(
        "{}Done: {} recompressed, {} already optimal",
        if dry_run { "Dry run " } else { "" },
        recompressed_count.load(Ordering::Relaxed),
        optimal_count.load(Ordering::Relaxed),
    );
    tracing::info!(
        "Space saved: {} of {} ({ratio:.1}%)",
        gc::format_bytes(bs),
        gc::format_bytes(bp),
    );

    Ok(())
}

async fn cmd_serve(cli: Cli) -> color_eyre::Result<()> {
    spawn_startup_timeout_extender();
    let bind_addr: String;
    let storage_backend: Box<dyn StorageBackend>;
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
                    Some(gc::init(&path, gc_config, Some(gc_metrics.clone()))?)
                } else {
                    None
                };
                gc_tracker = gc_t;
                tracing::info!("Using filesystem storage at {}", path.display());
                storage_root = Some(path.clone());
                Box::new(storage::filesystem::FilesystemBackend::new(path))
            },
            config::StorageConfig::NixStore => {
                tracing::info!("Serving from the local nix store");
                gc_tracker = None;
                Box::new(storage::nix_store::NixStoreBackend::new())
            },
            #[cfg(feature = "s3")]
            config::StorageConfig::S3 {
                bucket,
                region,
                endpoint,
                prefix,
            } => {
                gc_tracker = None;
                let s3_config = storage::s3::S3Config {
                    bucket,
                    region,
                    endpoint,
                    prefix,
                };
                Box::new(
                    tokio::runtime::Handle::current()
                        .block_on(storage::s3::S3Backend::new(s3_config))?,
                )
            },
            #[cfg(not(feature = "s3"))]
            config::StorageConfig::S3 { .. } => {
                return Err(color_eyre::eyre::eyre!(
                    "S3 storage backend requires the 's3' feature. Rebuild with: cargo build \
                     --features s3"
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
                    let max_size = gc::parse_byte_size(&gc_raw.max_size)?;
                    let target_size = gc_raw
                        .target_size
                        .as_deref()
                        .map(gc::parse_byte_size)
                        .transpose()?
                        .unwrap_or(max_size * 4 / 5);
                    let gc_config = gc::GcConfig {
                        max_size,
                        target_size,
                        gc_interval: std::time::Duration::from_secs(gc_raw.gc_interval_secs),
                    };
                    log_gc_config(&gc_config);
                    Some(gc::init_cas(
                        Arc::clone(&backend),
                        gc_config,
                        Some(gc_metrics.clone()),
                    ))
                } else {
                    None
                };
                gc_tracker = gc_t;
                Box::new(backend) as Box<dyn storage::StorageBackend>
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
            Box::new(storage::nix_store::NixStoreBackend::new())
        } else {
            let p = PathBuf::from(&storage_str);
            storage_root = Some(p.clone());
            Box::new(storage::filesystem::FilesystemBackend::new(p))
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

/// Send `READY=1` to systemd if the notify socket is available.
/// How long in-flight requests get to finish after a shutdown signal before
/// the server stops anyway. Kept well under systemd's stop timeout so the
/// clean-shutdown marker is always written.
const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolve on SIGTERM or SIGINT.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            },
            Err(e) => {
                tracing::warn!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            },
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received — draining connections");
    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Stopping]);
}

/// Resolve once the shutdown channel flips to `true`.
async fn wait_for_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Drive `serve` to completion, but once shutdown is requested give it at most
/// `SHUTDOWN_DRAIN_TIMEOUT` to drain (long-lived streams would otherwise hold
/// shutdown open until systemd sends SIGKILL).
async fn serve_with_drain_deadline<F>(
    serve: F,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()>
where
    F: std::future::IntoFuture<Output = std::io::Result<()>>,
{
    let serve = serve.into_future();
    tokio::pin!(serve);
    tokio::select! {
        res = &mut serve => return res,
        () = wait_for_shutdown(shutdown_rx) => {},
    }
    if let Ok(res) = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, serve).await {
        res
    } else {
        tracing::warn!(
            "connections still open after {SHUTDOWN_DRAIN_TIMEOUT:?} — shutting down anyway"
        );
        Ok(())
    }
}

fn notify_ready() {
    STARTUP_DONE.store(true, std::sync::atomic::Ordering::Release);
    if let Err(e) = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]) {
        tracing::warn!("sd_notify READY=1 failed (non-fatal): {e}");
    }
}

/// Set once READY=1 has been sent; stops the startup timeout extender.
static STARTUP_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How often the startup extender pings systemd, and how much time each ping
/// asks for. Each ping grants more than the interval, so the deadline never
/// lapses between pings.
const STARTUP_EXTEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const STARTUP_EXTEND_BY: std::time::Duration = std::time::Duration::from_secs(30);

/// Keep systemd from killing the service while startup is still working.
///
/// Opening a large database (rebuilding the WAL index, checkpointing a WAL
/// left by a crash) can take longer than `TimeoutStartSec`. Being killed
/// mid-start leaves the database unclean, so the next start does even more
/// work. While startup runs, this sends EXTEND_TIMEOUT_USEC so systemd keeps
/// waiting as long as the process is alive and making progress.
fn spawn_startup_timeout_extender() {
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        return;
    }
    let usec = u32::try_from(STARTUP_EXTEND_BY.as_micros()).unwrap_or(u32::MAX);
    std::thread::Builder::new()
        .name("sd-startup".into())
        .spawn(move || {
            while !STARTUP_DONE.load(std::sync::atomic::Ordering::Acquire) {
                let _ =
                    sd_notify::notify(false, &[sd_notify::NotifyState::ExtendTimeoutUsec(usec)]);
                std::thread::sleep(STARTUP_EXTEND_INTERVAL);
            }
        })
        .expect("failed to spawn startup timeout extender");
}

/// Spawn a watchdog thread that pings systemd at half the configured interval.
///
/// This runs on a dedicated OS thread rather than a tokio task so that watchdog
/// pings are not blocked when the async runtime is saturated with request handling.
fn spawn_watchdog() {
    let Some(watchdog_usec) = std::env::var("WATCHDOG_USEC")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };

    let interval =
        std::time::Duration::from_micros(watchdog_usec / 2).max(std::time::Duration::from_secs(1));

    std::thread::Builder::new()
        .name("sd-watchdog".into())
        .spawn(move || {
            loop {
                std::thread::sleep(interval);
                let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Watchdog]);
            }
        })
        .expect("failed to spawn watchdog thread");
}

/// Attempt systemd socket activation via inherited file descriptors.
///
/// Uses the `listenfd` crate which handles LISTEN_PID checking, FD_CLOEXEC,
/// and non-blocking mode safely.
fn try_socket_activation() -> color_eyre::Result<Option<tokio::net::TcpListener>> {
    let mut listenfd = listenfd::ListenFd::from_env();

    match listenfd.take_tcp_listener(0) {
        Ok(Some(std_listener)) => {
            std_listener.set_nonblocking(true)?;
            let listener = tokio::net::TcpListener::from_std(std_listener)?;
            Ok(Some(listener))
        },
        Ok(None) | Err(_) => Ok(None),
    }
}
