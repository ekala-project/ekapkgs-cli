//! CAS (content-addressed store) pull orchestration.
//!
//! Negotiates at the chunk level with the server, downloads only missing
//! chunks, reassembles NARs locally, and imports into the nix store.

use std::collections::{HashMap, HashSet};
use std::io::Write;

use data_encoding::HEXLOWER;
use ekapkgs_nix::nar::write_nar_streaming;
use ekapkgs_nix::store::store_path_hash;
use ekapkgs_protocol::ekapkgs::v1::{B3Digest, ChunkDownload, PathManifestEntry};
use futures::StreamExt;

use crate::chunk_store::ChunkStore;

/// Evict from the local chunk cache once it grows past this size.
const MAX_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB

/// Evict down to this size (80% of the cap).
const EVICT_TARGET_BYTES: u64 = MAX_CACHE_BYTES * 4 / 5;

/// Attempt a CAS-based pull for the given paths.
///
/// Returns the hashes of the `available` paths that were not imported:
/// all of them if the server does not support chunk-level negotiation or
/// has no CAS data, otherwise those that could not be reassembled. The
/// caller fetches those with NAR streaming or HTTP downloads. Returns
/// `Err` on actual failures.
pub async fn cas_pull(
    client: &mut crate::negotiate::Client,
    server_url: &str,
    want_hashes: Vec<String>,
    have_hashes: Vec<String>,
    available: &[PathManifestEntry],
    max_parallel: usize,
) -> color_eyre::Result<HashSet<String>> {
    let mut not_imported: HashSet<String> = available
        .iter()
        .filter_map(|e| store_path_hash(&e.store_path).map(str::to_owned))
        .collect();

    // 1. Open the client-side chunk store.
    let store = ChunkStore::open()?;

    // 2. Gather local chunk digests for the negotiation request.
    let have_chunks = store.all_chunk_digests()?;
    let have_set: HashSet<[u8; 32]> = have_chunks.iter().copied().collect();
    let have_count = have_chunks.len();
    if have_count > 0 {
        tracing::debug!("Local chunk store has {have_count} chunks");
    }

    // 3. Negotiate chunks with the server.
    let response =
        match crate::negotiate::negotiate_chunks(client, want_hashes, have_hashes, have_chunks)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // If the server doesn't support NegotiateChunks, signal fallback.
                if let Some(status) = e.downcast_ref::<tonic::Status>() {
                    if status.code() == tonic::Code::Unimplemented {
                        return Ok(not_imported);
                    }
                }
                return Err(e);
            },
        };

    if response.path_mappings.is_empty() {
        // Server returned no CAS data — nothing to do via CAS.
        return Ok(not_imported);
    }

    // 4. Index directory and file-chunk metadata from the response.
    store.index_response(&response)?;

    // 5. Download missing chunks in parallel, storing each as it arrives.
    //
    // With a bloom filter, the server leaves out chunks that hit a false
    // positive even though we don't have them. Find those from the
    // file-chunk mappings and fetch them too, or their paths can't be
    // reassembled.
    let mut to_download = response.missing_chunks.clone();
    let omitted = omitted_chunks(&response, &have_set);
    if !omitted.is_empty() {
        tracing::debug!(
            "Server omitted {} chunks we lack (bloom false positives); fetching them",
            omitted.len()
        );
        to_download.extend(omitted);
    }
    let missing_count = to_download.len();
    let total_size: u64 = to_download.iter().map(|c| c.size).sum();
    if missing_count > 0 {
        tracing::info!(
            "Downloading {missing_count} chunks ({} total)",
            ekapkgs_ui::format::format_bytes(total_size),
        );

        let bar = ekapkgs_ui::progress::download_bar(total_size);
        let http_client = reqwest::Client::new();
        let base_url = server_url.trim_end_matches('/');

        let mut downloads = futures::stream::iter(to_download.iter())
            .map(|chunk| download_chunk(&http_client, base_url, chunk))
            .buffer_unordered(max_parallel.max(1));

        let mut stored = Vec::with_capacity(missing_count);
        let mut any_failed = false;
        while let Some(result) = downloads.next().await {
            match result {
                Ok((digest, data, size)) => {
                    store.write_chunk_file(&digest, &data)?;
                    stored.push((digest, data.len() as u64));
                    bar.inc(size);
                },
                Err(e) => {
                    tracing::warn!("Chunk download failed: {e}");
                    any_failed = true;
                },
            }
        }
        store.record_chunks(&stored)?;

        bar.finish_and_clear();

        if any_failed {
            tracing::warn!(
                "Some chunks failed to download; paths that need them will fall back to NAR \
                 streaming"
            );
        }
    } else {
        tracing::info!("All chunks already available locally");
    }

    // 6. Reassemble NARs and stage for import.
    let staging = crate::download::Staging::new().await?;
    let entry_by_hash: HashMap<&str, &PathManifestEntry> =
        crate::download::entries_by_hash(available);

    let mut reassembled = Vec::new();
    let mut skipped = 0u64;
    let reassembly_bar =
        ekapkgs_ui::progress::item_bar(response.path_mappings.len() as u64, "paths");

    for mapping in &response.path_mappings {
        let hash = &mapping.store_path_hash;
        reassembly_bar.inc(1);
        let Some(root_node) = &mapping.root_node else {
            skipped += 1;
            continue;
        };
        let Some(entry) = entry_by_hash.get(hash.as_str()) else {
            tracing::warn!("No manifest entry for CAS path {hash}, skipping");
            skipped += 1;
            continue;
        };

        // Check what the server sent before using it to name files.
        let valid = match crate::manifest_entry::validate(entry) {
            Ok(valid) => valid,
            Err(e) => {
                tracing::warn!("Skipping CAS path {hash}: {e}");
                continue;
            },
        };

        // Write the NAR straight to the staging file, hashing as it goes.
        let nar_path = valid.nar_path(staging.path());
        let written = std::fs::create_dir_all(staging.path().join("nar"))
            .and_then(|()| std::fs::File::create(&nar_path))
            .map_err(color_eyre::Report::from)
            .and_then(|file| {
                let mut w = HashingWriter::new(std::io::BufWriter::new(file));
                write_nar_streaming(&mut w, root_node, &store)?;
                Ok(w.finish()?)
            });
        let digest = match written {
            Ok(digest) => digest,
            Err(e) => {
                tracing::warn!("NAR reassembly failed for {hash}: {e}");
                let _ = std::fs::remove_file(&nar_path);
                skipped += 1;
                continue;
            },
        };

        // Verify the reassembled NAR hash matches the expected hash from the
        // manifest. This catches corrupted chunks, incorrect file-chunk
        // mappings, or any other reassembly errors.
        if !nar_hash_matches(&digest, &entry.nar_hash) {
            tracing::warn!(
                "NAR hash mismatch for {hash} after CAS reassembly, skipping (will fall back)"
            );
            let _ = std::fs::remove_file(&nar_path);
            skipped += 1;
            continue;
        }

        valid.stage_narinfo(staging.path()).await?;
        reassembled.push((hash.as_str(), root_node));
    }

    reassembly_bar.finish_and_clear();

    if reassembled.is_empty() {
        return Ok(not_imported);
    }

    // 7. Import into the nix store.
    tracing::info!("Importing {} paths into store...", reassembled.len());
    staging.import()?;
    for (hash, _) in &reassembled {
        not_imported.remove(*hash);
    }

    // 8. Record CAS path mappings for future chunk inventory.
    if let Err(e) = store.record_cas_paths(reassembled.iter().copied()) {
        tracing::debug!("Could not record CAS paths: {e}");
    }

    // 9. Evict old chunks once the local store exceeds the size limit.
    if store
        .total_chunk_bytes()
        .is_ok_and(|total| total > MAX_CACHE_BYTES)
    {
        match store.evict_to_size(EVICT_TARGET_BYTES) {
            Ok(freed) if freed > 0 => {
                tracing::info!("Evicted {freed} bytes from local chunk cache");
            },
            Ok(_) => {},
            Err(e) => tracing::debug!("Chunk cache eviction failed: {e}"),
        }
    }

    if skipped > 0 {
        tracing::warn!(
            "{skipped} paths could not be reassembled from CAS chunks, falling back for them"
        );
    }
    Ok(not_imported)
}

/// Download one chunk and check its blake3 digest.
async fn download_chunk(
    client: &reqwest::Client,
    base_url: &str,
    chunk: &ChunkDownload,
) -> color_eyre::Result<([u8; 32], axum::body::Bytes, u64)> {
    let digest = chunk
        .digest
        .as_ref()
        .and_then(B3Digest::to_array)
        .ok_or_else(|| color_eyre::eyre::eyre!("invalid digest length for {}", chunk.url))?;

    let chunk_url = format!("{base_url}/{}", chunk.url);
    let resp = client.get(&chunk_url).send().await?;
    if !resp.status().is_success() {
        return Err(color_eyre::eyre::eyre!(
            "chunk download failed: {} {}",
            resp.status(),
            chunk_url,
        ));
    }

    let data = resp.bytes().await?;
    if blake3::hash(&data).as_bytes() != &digest {
        return Err(color_eyre::eyre::eyre!(
            "chunk digest mismatch for {}",
            chunk.url
        ));
    }

    Ok((digest, data, chunk.size))
}

/// A writer that computes the sha256 of everything written through it.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: sha2::Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        use sha2::Digest;
        Self {
            inner,
            hasher: sha2::Sha256::new(),
        }
    }

    /// Flush the inner writer and return the digest.
    fn finish(mut self) -> std::io::Result<Vec<u8>> {
        use sha2::Digest;
        self.inner.flush()?;
        Ok(self.hasher.finalize().to_vec())
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Whether `sha256` (a raw digest) matches the expected `nar_hash`, in any
/// encoding nix uses (`sha256:<nix32|hex|base64>` or SRI).
///
/// Fails closed: an unparseable hash or a non-sha256 algorithm is a mismatch,
/// so the path falls back to a download that nix verifies itself.
fn nar_hash_matches(sha256: &[u8], expected: &str) -> bool {
    let Some(expected) = ekapkgs_nix::hash::parse(expected) else {
        tracing::warn!("Unrecognised NAR hash {expected:?}, not trusting CAS reassembly");
        return false;
    };
    if expected.algo != "sha256" {
        tracing::warn!("Unsupported NAR hash algorithm {}", expected.algo);
        return false;
    }
    sha256 == expected.digest.as_slice()
}

/// Verify that the sha256 hash of `nar_bytes` matches `expected`.
#[cfg(test)]
fn verify_nar_hash(nar_bytes: &[u8], expected: &str) -> bool {
    use sha2::Digest;
    nar_hash_matches(sha2::Sha256::digest(nar_bytes).as_slice(), expected)
}

/// Chunks the reassembly needs that we neither have nor were told to
/// download.
///
/// When the client sends a bloom filter, any chunk that is a false positive
/// in it is treated as present by the server and left out of
/// `missing_chunks`. These are fetched from the same `cas/chunk/{hex}`
/// endpoint the server uses for `missing_chunks`.
fn omitted_chunks(
    response: &ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateResponse,
    have: &HashSet<[u8; 32]>,
) -> Vec<ChunkDownload> {
    let mut seen: HashSet<[u8; 32]> = response
        .missing_chunks
        .iter()
        .filter_map(|c| c.digest.as_ref()?.to_array())
        .collect();
    let mut out = Vec::new();
    for chunk in response.file_chunk_mappings.iter().flat_map(|m| &m.chunks) {
        let Some(d) = chunk.digest.as_ref().and_then(B3Digest::to_array) else {
            continue;
        };
        if have.contains(&d) || !seen.insert(d) {
            continue;
        }
        out.push(ChunkDownload {
            digest: Some(B3Digest::from(d)),
            size: chunk.size,
            url: format!("cas/chunk/{}", HEXLOWER.encode(&d)),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use ekapkgs_protocol::ekapkgs::v1::{ChunkMeta, ChunkNegotiateResponse, FileChunkMapping};

    use super::*;

    fn meta(d: u8, size: u64) -> ChunkMeta {
        ChunkMeta {
            digest: Some(B3Digest {
                digest: vec![d; 32],
            }),
            size,
        }
    }

    fn download(d: u8) -> ChunkDownload {
        ChunkDownload {
            digest: Some(B3Digest {
                digest: vec![d; 32],
            }),
            size: 1,
            url: String::new(),
        }
    }

    #[test]
    fn omitted_chunks_finds_bloom_false_positives() {
        // File needs chunks 1..=4 (chunk 2 twice). We have 1, the server sends
        // 3, so 2 and 4 were omitted (false positives in our bloom filter).
        let response = ChunkNegotiateResponse {
            missing_chunks: vec![download(3)],
            file_chunk_mappings: vec![
                FileChunkMapping {
                    file_digest: Some(B3Digest {
                        digest: vec![9; 32],
                    }),
                    chunks: vec![meta(1, 10), meta(2, 20), meta(3, 30)],
                },
                FileChunkMapping {
                    file_digest: Some(B3Digest {
                        digest: vec![8; 32],
                    }),
                    chunks: vec![meta(2, 20), meta(4, 40)],
                },
            ],
            ..Default::default()
        };
        let have: HashSet<[u8; 32]> = [[1u8; 32]].into_iter().collect();

        let omitted = omitted_chunks(&response, &have);
        let digests: Vec<u8> = omitted
            .iter()
            .map(|c| c.digest.as_ref().unwrap().digest[0])
            .collect();
        assert_eq!(digests, vec![2, 4]);
        assert_eq!(omitted[0].size, 20);
        assert_eq!(omitted[0].url, format!("cas/chunk/{}", "02".repeat(32)));
    }

    #[test]
    fn omitted_chunks_empty_when_server_sent_everything() {
        let response = ChunkNegotiateResponse {
            missing_chunks: vec![download(2)],
            file_chunk_mappings: vec![FileChunkMapping {
                file_digest: None,
                chunks: vec![meta(1, 10), meta(2, 20)],
            }],
            ..Default::default()
        };
        let have: HashSet<[u8; 32]> = [[1u8; 32]].into_iter().collect();
        assert!(omitted_chunks(&response, &have).is_empty());
    }

    #[test]
    fn verify_nar_hash_accepts_all_nix_encodings() {
        use sha2::Digest;
        let nar = b"nix-archive-1 test";
        let digest = sha2::Sha256::digest(nar);
        let hex = HEXLOWER.encode(&digest);
        let nix32 = ekapkgs_nix::hash::nix32_encode(&digest);
        let sri = format!("sha256-{}", data_encoding::BASE64.encode(digest.as_slice()));

        assert!(verify_nar_hash(nar, &format!("sha256:{hex}")));
        assert!(verify_nar_hash(nar, &format!("sha256:{nix32}")));
        assert!(verify_nar_hash(nar, &sri));
    }

    #[test]
    fn verify_nar_hash_fails_closed() {
        let nar = b"nix-archive-1 test";
        assert!(!verify_nar_hash(nar, &format!("sha256:{}", "0".repeat(64))));
        assert!(!verify_nar_hash(nar, "sha256:garbage"));
        assert!(!verify_nar_hash(nar, "blake3:abc"));
        assert!(!verify_nar_hash(nar, ""));
    }
}
