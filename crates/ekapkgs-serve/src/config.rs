use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub signing: SigningConfig,
    pub auth: Option<AuthConfig>,
    /// Zstd compression settings for HTTP responses and chunk storage.
    #[serde(default)]
    pub compression: CompressionConfig,
}

#[derive(Debug, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    /// Path to TLS certificate file (PEM).
    pub tls_cert_path: Option<PathBuf>,
    /// Path to TLS private key file (PEM).
    pub tls_key_path: Option<PathBuf>,
    /// Cache priority advertised in nix-cache-info. Default: 30.
    #[serde(default = "default_priority")]
    pub priority: u32,
    /// Client request timeout in seconds. Default: 30.
    #[serde(default = "default_request_timeout")]
    pub client_request_timeout_secs: u64,
    /// Timeout in seconds for uploads (every PUT: NARs, chunks, narinfos).
    /// A NAR upload can take minutes: it waits for an ingest slot, then
    /// transfers and ingests up to 8 GiB. A narinfo write waits for the
    /// store's write lock and completes even after a timeout, so a 408 would
    /// report a write that succeeded as failed. Default: 3600.
    #[serde(default = "default_upload_request_timeout")]
    pub upload_request_timeout_secs: u64,
    /// Most disk space NAR uploads waiting for an ingest slot may use to
    /// spool their bodies, e.g. "16GiB". A queued upload is read into an
    /// anonymous file in the storage directory rather than left unread on
    /// the socket, where clients with a TCP user timeout (reqwest's default
    /// is 30s) give up on it. Uploads beyond the limit wait unread. "0"
    /// disables spooling. Default: "16GiB".
    #[serde(default = "default_upload_spool_max_size")]
    pub upload_spool_max_size: String,
    /// Expose /metrics endpoint. Default: true.
    /// Set to false to disable the metrics endpoint entirely.
    /// Consider binding to a separate internal address or using a reverse proxy
    /// to restrict access to metrics in production.
    #[serde(default = "default_true")]
    pub enable_metrics: bool,
}

fn default_bind() -> String {
    "127.0.0.1:8080".to_owned()
}

fn default_priority() -> u32 {
    30
}

fn default_request_timeout() -> u64 {
    30
}

fn default_upload_request_timeout() -> u64 {
    3600
}

pub const DEFAULT_UPLOAD_SPOOL_MAX_SIZE: &str = "16GiB";

fn default_upload_spool_max_size() -> String {
    DEFAULT_UPLOAD_SPOOL_MAX_SIZE.to_owned()
}

#[derive(Debug, Deserialize)]
#[serde(tag = "backend")]
pub enum StorageConfig {
    #[serde(rename = "filesystem")]
    Filesystem {
        path: PathBuf,
        gc: Option<GcRawConfig>,
    },
    #[serde(rename = "nix-store")]
    NixStore,
    #[serde(rename = "castore")]
    Castore {
        /// Root directory for content-addressed chunk and directory storage.
        path: PathBuf,
        /// Optional GC configuration.
        gc: Option<GcRawConfig>,
    },
    /// Recognised so old configs parse, but not supported: selecting it fails
    /// at startup with an error.
    #[serde(rename = "s3")]
    #[allow(dead_code)]
    S3 {
        /// S3 bucket name.
        bucket: String,
        /// AWS region (e.g., "us-east-1").
        #[serde(default = "default_region")]
        region: String,
        /// Custom S3 endpoint for R2, MinIO, etc.
        endpoint: Option<String>,
        /// Key prefix for all objects (e.g., "cache/" for namespacing).
        #[serde(default)]
        prefix: String,
    },
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

#[derive(Debug, Deserialize)]
pub struct SigningConfig {
    pub secret_key_file: PathBuf,
    pub certificate: Option<CertificateConfig>,
    /// Additional certificates for threshold signing.
    #[serde(default)]
    pub certificates: Vec<CertificateConfig>,
    /// Threshold policy: require this many valid cert signatures.
    pub threshold: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct CertificateConfig {
    pub cert_file: PathBuf,
    pub private_key_file: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct GcRawConfig {
    /// Maximum cache size (e.g., "50GiB").
    pub max_size: String,
    /// GC target size (e.g., "40GiB"). Defaults to 80% of max_size.
    pub target_size: Option<String>,
    /// GC check interval in seconds. Default: 300.
    #[serde(default = "default_gc_interval")]
    pub gc_interval_secs: u64,
}

fn default_gc_interval() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompressionConfig {
    /// Master switch for HTTP response compression. Default: true.
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Zstd compression level for HTTP responses. Default: 3.
    #[serde(default = "default_compression_level")]
    pub level: i32,
    /// Enable long distance matching for NAR responses. Default: true.
    #[serde(default = "default_true")]
    pub long_distance_matching: bool,
    /// Zstd window_log parameter. 0 = auto (use cap). Default: 0.
    #[serde(default)]
    pub window_log: u32,
    /// Maximum concurrent LDM encoders across the server (about 40 MiB
    /// each). Default: 4.
    #[serde(default = "default_max_ldm_encoders")]
    pub max_ldm_encoders: u32,
    /// Zstd level for on-disk chunk storage (CAS). Default: 3.
    /// Ignored when `compress_chunks` is false.
    #[serde(default = "default_chunk_level")]
    pub chunk_level: i32,
    /// Compress individual CAS chunks on disk with zstd. Default: true.
    /// Disabling reduces CPU/memory at the cost of higher disk usage.
    #[serde(default = "default_true")]
    pub compress_chunks: bool,
    /// Compress reconstructed NARs before serving (Compression: zstd in
    /// narinfo). Default: false. When enabled, narinfo URLs use `.nar.zst`
    /// and FileHash/FileSize reflect the compressed output.
    #[serde(default)]
    pub compress_nars: bool,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            enable: true,
            level: 3,
            long_distance_matching: true,
            window_log: 0,
            max_ldm_encoders: default_max_ldm_encoders(),
            chunk_level: 3,
            compress_chunks: true,
            compress_nars: false,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_compression_level() -> i32 {
    3
}

/// Each long-distance-matching encoder holds a 32 MiB window plus tables
/// (about 40 MiB). Responses without a free permit are still compressed,
/// just without LDM.
fn default_max_ldm_encoders() -> u32 {
    4
}

fn default_chunk_level() -> i32 {
    3
}

#[derive(Debug, Deserialize)]
pub struct AuthConfig {
    /// Bearer tokens that are allowed to push to the cache.
    #[serde(default)]
    pub write_tokens: Vec<String>,
}

impl Config {
    pub fn load(path: &std::path::Path) -> color_eyre::Result<Self> {
        let contents = std::fs::read_to_string(path)?;
        let config: Config = toml::from_str(&contents)?;
        Ok(config)
    }
}
