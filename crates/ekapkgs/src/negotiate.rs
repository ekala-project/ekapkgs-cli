use ekapkgs_nix::bloom::BloomFilter;
use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
use ekapkgs_protocol::ekapkgs::v1::{
    B3Digest, ChunkNegotiateRequest, ChunkNegotiateResponse, Compression, NarChunk,
    NegotiateRequest, NegotiateResponse, StreamNarsRequest,
};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

/// A gRPC client for a cache server. Cheap to clone: clones share one
/// connection.
pub type Client = CacheServiceClient<Channel>;

/// Threshold above which we send a bloom filter instead of a flat list.
/// At 1000 chunks × 34 bytes ≈ 34 KB (flat list) vs ~1.2 KB (bloom filter).
const BLOOM_THRESHOLD: usize = 1_000;

/// Timeout for the initial gRPC handshake to verify the server is reachable.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Largest gRPC message the client sends or accepts.
const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// A gRPC endpoint for the cache server at `server_url`.
///
/// `https://` URLs connect over TLS, trusting the system's certificate
/// store (`SSL_CERT_FILE`, `/etc/ssl/certs`) and the bundled Mozilla roots.
/// `http://` URLs connect over plaintext HTTP/2.
pub fn endpoint(server_url: &str) -> color_eyre::Result<Endpoint> {
    let endpoint = Endpoint::from_shared(server_url.to_owned())?;
    if endpoint.uri().scheme_str() != Some("https") {
        return Ok(endpoint);
    }

    // The system store can be empty (e.g. a minimal container), which
    // tonic treats as an error; the bundled roots still work then.
    match endpoint
        .clone()
        .tls_config(ClientTlsConfig::new().with_enabled_roots())
    {
        Ok(endpoint) => Ok(endpoint),
        Err(e) => {
            tracing::debug!("system certificates unavailable ({e}); using bundled roots only");
            Ok(endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?)
        },
    }
}

fn client(channel: Channel) -> Client {
    CacheServiceClient::new(channel)
        .max_decoding_message_size(MAX_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_MESSAGE_SIZE)
}

/// Connect a gRPC client to the cache server at `server_url`.
pub async fn connect(server_url: &str) -> color_eyre::Result<Client> {
    Ok(client(endpoint(server_url)?.connect().await?))
}

/// A gRPC client for the cache server at `server_url` that connects on
/// first use (and reconnects after failures), for long-running processes.
pub fn connect_lazy(server_url: &str) -> color_eyre::Result<Client> {
    Ok(client(endpoint(server_url)?.connect_lazy()))
}

/// Check whether the cache server is reachable via a gRPC connect with a
/// short timeout.  Returns `Ok(())` on success or an error describing why
/// the server could not be reached.
pub async fn check_server(server_url: &str) -> color_eyre::Result<()> {
    let channel = endpoint(server_url)?
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(CONNECT_TIMEOUT)
        .connect()
        .await?;

    // Issue a trivial negotiate with empty want/have to confirm the service
    // is responding, not just that TCP connected.
    let request = tonic::Request::new(NegotiateRequest {
        want: Vec::new(),
        have: Vec::new(),
        accept_compression: Vec::new(),
        trust_roots: Vec::new(),
        supports_cas: false,
        target_hash: String::new(),
        expand_closure: false,
    });

    client(channel).negotiate(request).await?;
    Ok(())
}

/// Send a negotiate request to the ekapkgs cache server.
///
/// With `expand_closure`, the server expands the `want` set to the full
/// transitive runtime closure (following narinfo references), excluding
/// paths in `have` — `nix-store --realise` semantics.
pub async fn negotiate(
    client: &mut Client,
    want: Vec<String>,
    have: Vec<String>,
    expand_closure: bool,
) -> color_eyre::Result<NegotiateResponse> {
    let request = tonic::Request::new(NegotiateRequest {
        want,
        have,
        accept_compression: vec![Compression::Zstd as i32, Compression::Xz as i32],
        trust_roots: Vec::new(),
        supports_cas: true,
        target_hash: String::new(),
        expand_closure,
    });

    let response = client.negotiate(request).await?;
    Ok(response.into_inner())
}

/// Send a chunk-level negotiate request to the ekapkgs cache server.
///
/// When the number of local chunks exceeds `BLOOM_THRESHOLD`, sends a compact
/// bloom filter instead of the full list of digests.
pub async fn negotiate_chunks(
    client: &mut Client,
    want: Vec<String>,
    have: Vec<String>,
    have_chunks: Vec<[u8; 32]>,
) -> color_eyre::Result<ChunkNegotiateResponse> {
    let request = if have_chunks.len() > BLOOM_THRESHOLD {
        let mut bf = BloomFilter::new(have_chunks.len());
        for d in &have_chunks {
            bf.insert(d);
        }
        let num_hashes = bf.num_hashes();
        let bloom_bytes = bf.into_bytes();
        tracing::debug!(
            "Sending bloom filter ({} bytes, k={}) for {} chunks",
            bloom_bytes.len(),
            num_hashes,
            have_chunks.len(),
        );
        tonic::Request::new(ChunkNegotiateRequest {
            want,
            have,
            have_chunks: Vec::new(),
            have_chunks_bloom: bloom_bytes,
            bloom_num_hashes: num_hashes,
        })
    } else {
        tonic::Request::new(ChunkNegotiateRequest {
            want,
            have,
            have_chunks: have_chunks.into_iter().map(B3Digest::from).collect(),
            have_chunks_bloom: Vec::new(),
            bloom_num_hashes: 0,
        })
    };

    let response = client.negotiate_chunks(request).await?;
    Ok(response.into_inner())
}

/// Start a NAR streaming session with the ekapkgs cache server.
///
/// Returns a gRPC stream of `NarChunk` messages. The server sends NAR data
/// for each requested path in order, split into 64 KiB chunks.
pub async fn stream_nars(
    client: &mut Client,
    path_hashes: Vec<String>,
) -> color_eyre::Result<tonic::Streaming<NarChunk>> {
    let request = tonic::Request::new(StreamNarsRequest { path_hashes });
    let response = client.stream_nars(request).await?;
    Ok(response.into_inner())
}
