mod admin;
mod api;
mod caches;
mod compress;
mod compression;
mod config;
mod gc;
mod history;
mod http;
mod http_metrics;
mod memstats;
pub mod metrics;
mod server;
mod signing;
mod storage;
mod systemd;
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

use std::path::PathBuf;
use std::sync::Arc;

use admin::{cmd_generate_ca, cmd_issue_cert, cmd_token};
use caches::{DELTA_CACHE_MAX_BYTES, DeltaCache, NARINFO_CACHE_CAPACITY, NarInfoCache};
use clap::{Parser, Subcommand};
use compress::cmd_compress_chunks;
use server::cmd_serve;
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
    pub storage: Arc<dyn StorageBackend>,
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
