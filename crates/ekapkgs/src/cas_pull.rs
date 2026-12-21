//! CAS (content-addressed store) pull orchestration.
//!
//! Negotiates at the chunk level with the server, downloads only missing
//! chunks, reassembles NARs locally, and imports into the nix store.

use std::collections::{HashMap, HashSet};

use ekapkgs_nix::nar::write_nar_streaming;
use ekapkgs_protocol::ekapkgs::v1::{B3Digest, ChunkDownload, PathManifestEntry};
use futures::StreamExt;

use crate::chunk_store::ChunkStore;

/// Attempt a CAS-based pull for the given paths.
///
/// Returns `Ok(true)` if the CAS pull succeeded and all paths were imported.
/// Returns `Ok(false)` if the server does not support chunk-level negotiation,
/// or if some paths could not be reassembled (the caller should fall back to
/// NAR streaming or HTTP downloads, which skip paths already imported here).
/// Returns `Err` on actual failures.
pub async fn cas_pull(
    server_url: &str,
    want_hashes: Vec<String>,
    have_hashes: Vec<String>,
    available: &[PathManifestEntry],
    max_parallel: usize,
) -> color_eyre::Result<bool> {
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
        match crate::negotiate::negotiate_chunks(server_url, want_hashes, have_hashes, have_chunks)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // If the server doesn't support NegotiateChunks, signal fallback.
                if let Some(status) = e.downcast_ref::<tonic::Status>() {
                    if status.code() == tonic::Code::Unimplemented {
                        return Ok(false);
                    }
                }
                return Err(e);
            },
        };

    if response.path_mappings.is_empty() {
        // Server returned no CAS data — nothing to do via CAS.
        return Ok(false);
    }

    // 4. Index directory and file-chunk metadata from the response.
    store.index_response(&response)?;

    // 5. Download missing chunks in parallel.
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

        let results = futures::stream::iter(to_download.iter())
            .map(|chunk| {
                let client = http_client.clone();
                let base = base_url.to_owned();
                let url = chunk.url.clone();
                let size = chunk.size;
                let expected_digest = chunk
                    .digest
                    .as_ref()
                    .map(|d| d.digest.clone())
                    .unwrap_or_default();
                async move {
                    let chunk_url = format!("{base}/{url}");
                    let resp = client.get(&chunk_url).send().await?;

                    if !resp.status().is_success() {
                        return Err(color_eyre::eyre::eyre!(
                            "chunk download failed: {} {}",
                            resp.status(),
                            chunk_url,
                        ));
                    }

                    let data = resp.bytes().await?;

                    // Verify blake3 digest.
                    let actual_hash = blake3::hash(&data);
                    if actual_hash.as_bytes() != expected_digest.as_slice() {
                        return Err(color_eyre::eyre::eyre!("chunk digest mismatch for {url}"));
                    }

                    let digest: [u8; 32] = expected_digest
                        .as_slice()
                        .try_into()
                        .map_err(|_| color_eyre::eyre::eyre!("invalid digest length"))?;

                    Ok::<_, color_eyre::Report>((digest, data.to_vec(), size))
                }
            })
            .buffer_unordered(max_parallel)
            .collect::<Vec<_>>()
            .await;

        let mut any_failed = false;
        for result in results {
            match result {
                Ok((digest, data, size)) => {
                    store.store_chunk(&digest, &data)?;
                    bar.inc(size);
                },
                Err(e) => {
                    tracing::warn!("Chunk download failed: {e}");
                    any_failed = true;
                },
            }
        }

        bar.finish_and_clear();

        if any_failed {
            tracing::warn!("Some chunks failed to download, falling back to NAR streaming");
            return Ok(false);
        }
    } else {
        tracing::info!("All chunks already available locally");
    }

    // 6. Reassemble NARs and stage for import.
    let staging_dir = tempfile::tempdir()?;
    let nar_dir = staging_dir.path().join("nar");
    tokio::fs::create_dir_all(&nar_dir).await?;

    tokio::fs::write(
        staging_dir.path().join("nix-cache-info"),
        "StoreDir: /nix/store\n",
    )
    .await?;

    let entry_by_hash: HashMap<&str, &PathManifestEntry> = available
        .iter()
        .filter_map(|e| {
            let hash = e.store_path.rsplit('/').next()?.split('-').next()?;
            Some((hash, e))
        })
        .collect();

    let mut reassembled = 0u64;
    let mut skipped = 0u64;
    let reassembly_bar =
        ekapkgs_ui::progress::item_bar(response.path_mappings.len() as u64, "paths");

    for mapping in &response.path_mappings {
        let hash = &mapping.store_path_hash;
        let Some(root_node) = &mapping.root_node else {
            skipped += 1;
            reassembly_bar.inc(1);
            continue;
        };
        let Some(entry) = entry_by_hash.get(hash.as_str()) else {
            tracing::warn!("No manifest entry for CAS path {hash}, skipping");
            skipped += 1;
            reassembly_bar.inc(1);
            continue;
        };

        // Stream NAR directly from CAS chunks — only one file's data is
        // in memory at a time.
        let nar_path = staging_dir.path().join(&entry.url);
        if let Some(parent) = nar_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let nar_bytes = {
            let mut buf = Vec::new();
            match write_nar_streaming(&mut buf, root_node, &store) {
                Ok(()) => buf,
                Err(e) => {
                    tracing::warn!("NAR reassembly failed for {hash}: {e}");
                    skipped += 1;
                    reassembly_bar.inc(1);
                    continue;
                },
            }
        };

        // Verify the reassembled NAR hash matches the expected hash from the
        // manifest. This catches corrupted chunks, incorrect file-chunk
        // mappings, or any other reassembly errors.
        if !verify_nar_hash(&nar_bytes, &entry.nar_hash) {
            tracing::warn!(
                "NAR hash mismatch for {hash} after CAS reassembly, skipping (will fall back)"
            );
            skipped += 1;
            reassembly_bar.inc(1);
            continue;
        }

        tokio::fs::write(&nar_path, &nar_bytes).await?;

        // Write narinfo.
        let narinfo_text = crate::download::build_narinfo_text(entry);
        let narinfo_path = staging_dir.path().join(format!("{hash}.narinfo"));
        tokio::fs::write(&narinfo_path, narinfo_text).await?;

        reassembled += 1;
        reassembly_bar.inc(1);
    }

    reassembly_bar.finish_and_clear();

    if reassembled == 0 {
        return Ok(false);
    }

    // 7. Import into the nix store.
    tracing::info!("Importing {reassembled} paths into store...");
    ekapkgs_nix::store::import_from_local_cache(staging_dir.path())?;

    // 8. Record CAS path mappings for future chunk inventory.
    for mapping in &response.path_mappings {
        if let Some(root_node) = &mapping.root_node {
            let _ = store.record_cas_path(&mapping.store_path_hash, root_node);
        }
    }

    // 9. Evict old chunks if the local store exceeds the size limit.
    const DEFAULT_MAX_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
    let target = DEFAULT_MAX_CACHE_BYTES * 4 / 5; // evict to 80%
    if let Ok(freed) = store.evict_to_size(target) {
        if freed > 0 {
            tracing::info!("Evicted {freed} bytes from local chunk cache");
        }
    }

    if skipped > 0 {
        tracing::warn!(
            "{skipped} paths could not be reassembled from CAS chunks, falling back for them"
        );
        return Ok(false);
    }
    Ok(true)
}

/// Verify that the sha256 hash of `nar_bytes` matches the expected
/// `nar_hash`, in any encoding nix uses (`sha256:<nix32|hex|base64>` or SRI).
///
/// Fails closed: an unparseable hash or a non-sha256 algorithm is a mismatch,
/// so the path falls back to a download that nix verifies itself.
fn verify_nar_hash(nar_bytes: &[u8], expected: &str) -> bool {
    let Some(expected) = ekapkgs_nix::hash::parse(expected) else {
        tracing::warn!("Unrecognised NAR hash {expected:?}, not trusting CAS reassembly");
        return false;
    };
    if expected.algo != "sha256" {
        tracing::warn!("Unsupported NAR hash algorithm {}", expected.algo);
        return false;
    }

    use sha2::Digest;
    sha2::Sha256::digest(nar_bytes).as_slice() == expected.digest.as_slice()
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
        .filter_map(|c| c.digest.as_ref()?.digest.as_slice().try_into().ok())
        .collect();
    let mut out = Vec::new();
    for chunk in response.file_chunk_mappings.iter().flat_map(|m| &m.chunks) {
        let Some(digest) = chunk.digest.as_ref() else {
            continue;
        };
        let Ok(d) = <[u8; 32]>::try_from(digest.digest.as_slice()) else {
            continue;
        };
        if have.contains(&d) || !seen.insert(d) {
            continue;
        }
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        out.push(ChunkDownload {
            digest: Some(B3Digest { digest: d.to_vec() }),
            size: chunk.size,
            url: format!("cas/chunk/{hex}"),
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
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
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
