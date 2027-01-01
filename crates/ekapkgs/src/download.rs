use std::collections::{HashMap, HashSet};
use std::path::Path;

use ekapkgs_nix::store::store_path_hash;
use ekapkgs_protocol::ekapkgs::v1::{NegotiateResponse, PathManifestEntry};
use futures::StreamExt;

/// Full local store paths the client already has, by hash part.
///
/// The server names a delta's base by hash only; this resolves it to the
/// path `nix-store --dump` needs.
pub type LocalPaths = HashMap<String, String>;

/// A temporary directory laid out as a local binary cache, for staging
/// downloaded NARs before `nix copy` imports them.
pub(crate) struct Staging {
    dir: tempfile::TempDir,
}

impl Staging {
    /// Create the directory with its `nar/` subdirectory and
    /// `nix-cache-info`, so nix recognizes it as a binary cache.
    pub async fn new() -> color_eyre::Result<Self> {
        let dir = tempfile::tempdir()?;
        tokio::fs::create_dir_all(dir.path().join("nar")).await?;
        tokio::fs::write(dir.path().join("nix-cache-info"), "StoreDir: /nix/store\n").await?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Import everything staged into the nix store.
    pub fn import(&self) -> color_eyre::Result<()> {
        ekapkgs_nix::store::import_from_local_cache(self.path())?;
        Ok(())
    }
}

/// Manifest entries keyed by the hash part of their store path.
pub(crate) fn entries_by_hash(
    available: &[PathManifestEntry],
) -> HashMap<&str, &PathManifestEntry> {
    available
        .iter()
        .filter_map(|e| Some((store_path_hash(&e.store_path)?, e)))
        .collect()
}

/// The path hashes of `response` in download order: the plan's batches,
/// then any available path the plan leaves out.
fn ordered_hashes(response: &NegotiateResponse) -> Vec<String> {
    let mut hashes: Vec<String> = response
        .download_plan
        .as_ref()
        .map(|p| {
            p.batches
                .iter()
                .flat_map(|b| b.paths.iter().cloned())
                .collect()
        })
        .unwrap_or_default();
    let planned: HashSet<String> = hashes.iter().cloned().collect();
    for entry in &response.available {
        if let Some(hash) = store_path_hash(&entry.store_path) {
            if !planned.contains(hash) {
                hashes.push(hash.to_owned());
            }
        }
    }
    hashes
}

/// `response` narrowed to the available paths whose hashes are in `keep`.
pub(crate) fn subset(response: &NegotiateResponse, keep: &HashSet<String>) -> NegotiateResponse {
    let mut out = response.clone();
    out.available
        .retain(|e| store_path_hash(&e.store_path).is_some_and(|h| keep.contains(h)));
    out.ca_path_mappings
        .retain(|m| keep.contains(&m.store_path_hash));
    if let Some(plan) = &mut out.download_plan {
        for batch in &mut plan.batches {
            batch.paths.retain(|h| keep.contains(h));
        }
        plan.batches.retain(|b| !b.paths.is_empty());
    }
    out.total_download_size = out.available.iter().map(|e| e.file_size).sum();
    out.total_nar_size = out.available.iter().map(|e| e.nar_size).sum();
    out
}

/// Download NARs according to the negotiate response and import into the nix store.
///
/// Downloads NARs in parallel (per batch), stages them in a temp directory
/// structured as a local binary cache, then imports via `nix copy`.
pub async fn download_and_import(
    server_url: &str,
    response: &NegotiateResponse,
    local: &LocalPaths,
    max_parallel: usize,
) -> color_eyre::Result<()> {
    if response.available.is_empty() {
        return Ok(());
    }

    let staging = Staging::new().await?;

    let total_paths = response.available.len() as u64;
    let bar = ekapkgs_ui::progress::item_bar(total_paths, "paths");

    let entry_by_hash = entries_by_hash(&response.available);

    // Process batches in order (dependencies first); paths the plan leaves
    // out come last, one at a time.
    let mut batches: Vec<Vec<&PathManifestEntry>> = response
        .download_plan
        .as_ref()
        .map(|p| &p.batches[..])
        .unwrap_or(&[])
        .iter()
        .map(|batch| {
            batch
                .paths
                .iter()
                .filter_map(|hash| entry_by_hash.get(hash.as_str()).copied())
                .collect()
        })
        .collect();
    let planned: HashSet<&str> = batches
        .iter()
        .flatten()
        .filter_map(|e| store_path_hash(&e.store_path))
        .collect();
    batches.extend(
        response
            .available
            .iter()
            .filter(|e| store_path_hash(&e.store_path).is_none_or(|h| !planned.contains(h)))
            .map(|e| vec![e]),
    );

    let http_client = reqwest::Client::new();
    let base_url = server_url.trim_end_matches('/');

    for batch in batches {
        // Download all paths in this batch in parallel.
        let results = futures::stream::iter(batch)
            .map(|entry| {
                let client = &http_client;
                let staging = staging.path();
                async move {
                    download_single(client, base_url, entry, local, staging)
                        .await
                        .map_err(|e| (entry, e))
                }
            })
            .buffer_unordered(max_parallel.max(1))
            .collect::<Vec<_>>()
            .await;

        for result in results {
            match result {
                Ok(()) => bar.inc(1),
                Err((entry, e)) => {
                    tracing::warn!("Download failed for {}: {e}", entry.store_path);
                },
            }
        }
    }

    bar.finish_and_clear();

    // Import everything into the nix store.
    tracing::info!("Importing into store...");
    staging.import()
}

/// Download a single NAR and write its narinfo + NAR to the staging directory.
async fn download_single(
    client: &reqwest::Client,
    base_url: &str,
    entry: &PathManifestEntry,
    local: &LocalPaths,
    staging_dir: &Path,
) -> color_eyre::Result<()> {
    // Check what the server sent before using it to name files.
    let valid = crate::manifest_entry::validate(entry)?;
    let hash = valid.hash;

    // Try delta download if available, fall back to full NAR.
    let mut nar_data = None;
    if !entry.delta_url.is_empty() && !entry.delta_base_hash.is_empty() {
        let delta_url = format!("{base_url}/{}", entry.delta_url);
        let resp = client.get(&delta_url).send().await?;

        if resp.status().is_success() {
            let delta_bytes = resp.bytes().await?;
            match apply_delta(delta_bytes.to_vec(), &entry.delta_base_hash, local).await {
                Ok(nar) => nar_data = Some(nar),
                Err(e) => {
                    tracing::warn!("Delta apply failed for {hash}, downloading full NAR: {e}");
                },
            }
        }
    }

    match nar_data {
        Some(nar) => valid.stage(staging_dir, &nar).await,
        None => {
            let nar = download_full_nar(client, base_url, &entry.url).await?;
            valid.stage(staging_dir, &nar).await
        },
    }
}

/// Download a full NAR via HTTP GET.
async fn download_full_nar(
    client: &reqwest::Client,
    base_url: &str,
    url: &str,
) -> color_eyre::Result<axum::body::Bytes> {
    let nar_url = format!("{base_url}/{url}");
    let resp = client.get(&nar_url).send().await?;

    if !resp.status().is_success() {
        return Err(color_eyre::eyre::eyre!(
            "NAR download failed: {} {}",
            resp.status(),
            nar_url
        ));
    }

    Ok(resp.bytes().await?)
}

/// Stream NARs over gRPC and import into the nix store.
///
/// Uses a single gRPC server-side stream instead of individual HTTP downloads.
/// The server sends NAR data for each path in dependency order, split into
/// 64 KiB chunks.
///
/// Returns the hashes of available paths that were not imported (not sent,
/// failed validation, or a delta that could not be applied), so the caller
/// can fetch them another way.
pub async fn stream_and_import(
    client: &mut crate::negotiate::Client,
    response: &NegotiateResponse,
    local: &LocalPaths,
) -> color_eyre::Result<HashSet<String>> {
    if response.available.is_empty() {
        return Ok(HashSet::new());
    }

    let staging = Staging::new().await?;
    let entry_by_hash = entries_by_hash(&response.available);
    let all_hashes = ordered_hashes(response);
    let mut not_imported: HashSet<String> = all_hashes.iter().cloned().collect();

    let bar = ekapkgs_ui::progress::download_bar(response.total_download_size);

    // Start the gRPC stream.
    let mut stream = crate::negotiate::stream_nars(client, all_hashes).await?;

    let mut current_hash = String::new();
    let mut current_buf: Vec<u8> = Vec::new();
    let mut current_is_delta = false;
    let mut paths_received = 0u64;

    while let Some(chunk) = stream.message().await? {
        if chunk.path_hash != current_hash {
            current_hash.clone_from(&chunk.path_hash);
            current_buf.clear();
            current_is_delta = chunk.is_delta;
            if chunk.file_size > 0 {
                current_buf.reserve(chunk.file_size as usize);
            }
        }

        bar.inc(chunk.data.len() as u64);
        current_buf.extend_from_slice(&chunk.data);

        if !chunk.last {
            continue;
        }
        let data = std::mem::take(&mut current_buf);
        let Some(entry) = entry_by_hash.get(current_hash.as_str()) else {
            tracing::warn!("Received NAR for unknown hash {current_hash}, skipping");
            continue;
        };
        let valid = match crate::manifest_entry::validate(entry) {
            Ok(valid) => valid,
            Err(e) => {
                tracing::warn!("Skipping {current_hash}: {e}");
                continue;
            },
        };

        // If this is a delta, decompress using the base NAR as dictionary.
        // A delta that can't be applied leaves the path for the next tier.
        let nar_data = if current_is_delta && !entry.delta_base_hash.is_empty() {
            match apply_delta(data, &entry.delta_base_hash, local).await {
                Ok(nar) => nar,
                Err(e) => {
                    tracing::warn!("Delta decompression failed for {current_hash}: {e}");
                    continue;
                },
            }
        } else {
            data
        };

        valid.stage(staging.path(), &nar_data).await?;
        not_imported.remove(&current_hash);
        paths_received += 1;
    }

    bar.finish_and_clear();

    if paths_received > 0 {
        tracing::info!("Importing {paths_received} paths into store...");
        staging.import()?;
    }

    Ok(not_imported)
}

/// Build a narinfo text string from a PathManifestEntry.
pub(crate) fn build_narinfo_text(entry: &PathManifestEntry) -> String {
    let compression = match entry.compression {
        c if c == ekapkgs_protocol::ekapkgs::v1::Compression::Zstd as i32 => "zstd",
        c if c == ekapkgs_protocol::ekapkgs::v1::Compression::Xz as i32 => "xz",
        _ => "none",
    };
    narinfo_text(&NarinfoFields {
        store_path: &entry.store_path,
        url: &entry.url,
        compression,
        file_hash: &entry.file_hash,
        file_size: entry.file_size,
        nar_hash: &entry.nar_hash,
        nar_size: entry.nar_size,
        references: &entry.references,
        signatures: &entry.signatures,
        ca: &entry.ca,
    })
}

/// The fields of a narinfo file.
pub(crate) struct NarinfoFields<'a> {
    pub store_path: &'a str,
    pub url: &'a str,
    pub compression: &'a str,
    /// Omitted when empty.
    pub file_hash: &'a str,
    /// Omitted when zero.
    pub file_size: u64,
    pub nar_hash: &'a str,
    pub nar_size: u64,
    /// Full store paths or bare names; written as names.
    pub references: &'a [String],
    pub signatures: &'a [String],
    /// Omitted when empty.
    pub ca: &'a str,
}

/// Render narinfo text.
pub(crate) fn narinfo_text(f: &NarinfoFields<'_>) -> String {
    use std::fmt::Write;

    let mut narinfo = String::new();
    let _ = writeln!(narinfo, "StorePath: {}", f.store_path);
    let _ = writeln!(narinfo, "URL: {}", f.url);
    let _ = writeln!(narinfo, "Compression: {}", f.compression);
    if !f.file_hash.is_empty() {
        let _ = writeln!(narinfo, "FileHash: {}", f.file_hash);
    }
    if f.file_size > 0 {
        let _ = writeln!(narinfo, "FileSize: {}", f.file_size);
    }
    let _ = writeln!(narinfo, "NarHash: {}", f.nar_hash);
    let _ = writeln!(narinfo, "NarSize: {}", f.nar_size);
    if !f.references.is_empty() {
        let refs: Vec<&str> = f
            .references
            .iter()
            .map(|r| r.rsplit('/').next().unwrap_or(r.as_str()))
            .collect();
        let _ = writeln!(narinfo, "References: {}", refs.join(" "));
    }
    for sig in f.signatures {
        let _ = writeln!(narinfo, "Sig: {sig}");
    }
    if !f.ca.is_empty() {
        let _ = writeln!(narinfo, "CA: {}", f.ca);
    }
    narinfo
}

/// Apply a zstd-dict-compressed delta to reconstruct a full NAR.
///
/// Resolves `base_hash` to a local store path through `local`, reads the
/// base NAR via `nix-store --dump`, then decompresses the delta using the
/// base NAR as a zstd dictionary.
async fn apply_delta(
    delta: Vec<u8>,
    base_hash: &str,
    local: &LocalPaths,
) -> color_eyre::Result<Vec<u8>> {
    let base_path = local.get(base_hash).ok_or_else(|| {
        color_eyre::eyre::eyre!("delta base {base_hash} is not a known local path")
    })?;

    // Read the base NAR from the local store.
    let output = tokio::process::Command::new("nix-store")
        .arg("--dump")
        .arg(base_path)
        .output()
        .await?;

    if !output.status.success() {
        return Err(color_eyre::eyre::eyre!(
            "failed to dump base NAR {base_path}"
        ));
    }

    let base_nar = output.stdout;

    // Decompress the delta using the base NAR as dictionary (CPU-bound).
    tokio::task::spawn_blocking(move || decompress_delta(&delta, &base_nar)).await?
}

/// Decompress a zstd delta made with `base_nar` as its dictionary.
fn decompress_delta(delta: &[u8], base_nar: &[u8]) -> color_eyre::Result<Vec<u8>> {
    use std::io::Read;
    let mut decoder = zstd::Decoder::with_dictionary(delta, base_nar)?;
    let mut result = Vec::new();
    decoder.read_to_end(&mut result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use ekapkgs_protocol::ekapkgs::v1::{DownloadBatch, DownloadPlan};

    use super::*;

    const H1: &str = "00000000000000000000000000000001";
    const H2: &str = "00000000000000000000000000000002";
    const H3: &str = "00000000000000000000000000000003";

    fn entry(hash: &str) -> PathManifestEntry {
        PathManifestEntry {
            store_path: format!("/nix/store/{hash}-p"),
            file_size: 10,
            nar_size: 20,
            ..Default::default()
        }
    }

    fn response() -> NegotiateResponse {
        NegotiateResponse {
            available: vec![entry(H1), entry(H2), entry(H3)],
            download_plan: Some(DownloadPlan {
                batches: vec![
                    DownloadBatch {
                        paths: vec![H1.to_owned()],
                        ..Default::default()
                    },
                    DownloadBatch {
                        paths: vec![H2.to_owned()],
                        ..Default::default()
                    },
                ],
            }),
            ..Default::default()
        }
    }

    #[test]
    fn ordered_hashes_appends_unplanned() {
        assert_eq!(ordered_hashes(&response()), [H1, H2, H3]);
    }

    #[test]
    fn subset_keeps_only_requested_paths() {
        let keep: HashSet<String> = [H2.to_owned(), H3.to_owned()].into_iter().collect();
        let sub = subset(&response(), &keep);
        let paths: Vec<&str> = sub
            .available
            .iter()
            .map(|e| e.store_path.as_str())
            .collect();
        assert_eq!(
            paths,
            [format!("/nix/store/{H2}-p"), format!("/nix/store/{H3}-p")]
        );
        let batches = &sub.download_plan.unwrap().batches;
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].paths, [H2]);
        assert_eq!(sub.total_download_size, 20);
        assert_eq!(sub.total_nar_size, 40);
    }

    #[test]
    fn delta_roundtrip_with_dictionary() {
        let base = b"nix-archive-1 base contents shared by both versions".repeat(20);
        let mut target = base.clone();
        target.extend_from_slice(b" and a small change");
        let mut enc = zstd::Encoder::with_dictionary(Vec::new(), 3, &base).unwrap();
        std::io::Write::write_all(&mut enc, &target).unwrap();
        let delta = enc.finish().unwrap();
        assert_eq!(decompress_delta(&delta, &base).unwrap(), target);
    }

    #[tokio::test]
    async fn delta_with_unknown_base_fails() {
        let err = apply_delta(Vec::new(), H1, &LocalPaths::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a known local path"), "{err}");
    }

    #[test]
    fn narinfo_text_layout() {
        let entry = PathManifestEntry {
            store_path: format!("/nix/store/{H1}-p"),
            url: "nar/x.nar.zst".to_owned(),
            compression: ekapkgs_protocol::ekapkgs::v1::Compression::Zstd as i32,
            file_hash: "sha256:f".to_owned(),
            file_size: 5,
            nar_hash: "sha256:n".to_owned(),
            nar_size: 9,
            references: vec![format!("/nix/store/{H2}-q"), format!("{H3}-r")],
            signatures: vec!["k:s".to_owned()],
            ca: String::new(),
            ..Default::default()
        };
        assert_eq!(
            build_narinfo_text(&entry),
            format!(
                "StorePath: /nix/store/{H1}-p\nURL: nar/x.nar.zst\nCompression: zstd\nFileHash: \
                 sha256:f\nFileSize: 5\nNarHash: sha256:n\nNarSize: 9\nReferences: {H2}-q \
                 {H3}-r\nSig: k:s\n"
            )
        );
    }
}
