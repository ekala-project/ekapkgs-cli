use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ekapkgs_protocol::ekapkgs::v1::cache_service_server::CacheService;
use ekapkgs_protocol::ekapkgs::v1::{
    AllocatorStats, B3Digest, CaDirectoryData, CaPathMapping, CacheHistoryRequest,
    CacheHistoryResponse, CacheHistorySnapshot, CacheStatusRequest, CacheStatusResponse,
    ChunkDownload, ChunkMeta, ChunkNegotiateRequest, ChunkNegotiateResponse, Compression,
    DownloadBatch, DownloadPlan, FileChunkMapping, GcStatus, MemoryStats, NarChunk,
    NegotiateRequest, NegotiateResponse, PathManifestEntry, PushNegotiateRequest,
    PushNegotiateResponse, StreamNarsRequest,
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

/// Maximum size of each NarChunk payload (64 KiB).
const NAR_CHUNK_SIZE: usize = 65_536;

use crate::AppState;

pub struct NegotiateService {
    pub state: Arc<AppState>,
}

#[tonic::async_trait]
impl CacheService for NegotiateService {
    type StreamNarsStream = ReceiverStream<Result<NarChunk, Status>>;

    async fn negotiate(
        &self,
        request: Request<NegotiateRequest>,
    ) -> Result<Response<NegotiateResponse>, Status> {
        let req = request.into_inner();

        // Cap the number of entries to prevent excessive server-side processing.
        const MAX_WANT_ENTRIES: usize = 10_000;
        if req.want.len() > MAX_WANT_ENTRIES {
            return Err(Status::invalid_argument(format!(
                "too many want entries (max {MAX_WANT_ENTRIES})"
            )));
        }

        self.state.metrics.negotiate_requests_total.inc();
        self.state
            .metrics
            .negotiate_paths_requested
            .with_label_values(&[])
            .observe(req.want.len() as f64);

        let have_set: HashSet<&str> = req.have.iter().map(std::string::String::as_str).collect();

        // If expand_closure is set, BFS from the want hashes through
        // narinfo references to collect the full transitive runtime closure.
        let want_hashes = if req.expand_closure {
            expand_closure_hashes(&req.want, &have_set, &self.state)
        } else {
            req.want.clone()
        };

        let mut total_download_size: u64 = 0;
        let mut total_nar_size: u64 = 0;

        // Batch-query narinfo for all wanted paths on the blocking pool
        // so we don't block the async runtime during DB I/O.
        // Uses SQL IN clause batching when the backend supports it.
        let query_state = Arc::clone(&self.state);
        let want_hashes_owned = want_hashes.clone();
        let (mut narinfo_results, unavailable) = tokio::task::spawn_blocking(move || {
            query_state
                .storage
                .batch_get_narinfo(&want_hashes_owned)
                .unwrap_or_else(|e| {
                    tracing::warn!("batch_get_narinfo failed: {e}");
                    (Vec::new(), want_hashes_owned)
                })
        })
        .await
        .map_err(|e| Status::internal(format!("spawn_blocking join: {e}")))?;

        // Sign and build manifest entries (CPU-bound, runs on async thread).
        let mut available: Vec<PathManifestEntry> = Vec::with_capacity(narinfo_results.len());
        for (_hash, mut ni) in narinfo_results.drain(..) {
            let fingerprint = crate::signing::NarInfoSigner::fingerprint(
                &ni.store_path,
                &ni.nar_hash,
                ni.nar_size,
                &ni.references,
            );
            self.state
                .signer
                .apply_signature(&mut ni.signatures, &fingerprint);

            let compression = match ni.compression.as_str() {
                "zstd" => Compression::Zstd as i32,
                "xz" => Compression::Xz as i32,
                "none" | "" => Compression::None as i32,
                _ => Compression::Unspecified as i32,
            };

            total_download_size += ni.file_size;
            total_nar_size += ni.nar_size;

            available.push(PathManifestEntry {
                store_path: ni.store_path,
                nar_hash: ni.nar_hash,
                nar_size: ni.nar_size,
                references: ni.references,
                signatures: ni.signatures,
                cert_signature: None,
                cert_signatures: Vec::new(),
                ca: ni.ca.unwrap_or_default(),
                url: ni.url,
                compression,
                file_hash: ni.file_hash,
                file_size: ni.file_size,
                delta_base_hash: String::new(),
                delta_url: String::new(),
                delta_size: 0,
            });
        }

        // Apply certificate-based signatures if configured.
        // Collect all signers (primary + additional for threshold signing).
        let mut all_signers: Vec<&crate::signing::CertSigner> = Vec::new();
        if let Some(ref cs) = self.state.cert_signer {
            all_signers.push(cs);
        }
        all_signers.extend(self.state.cert_signers.iter());

        let certificate_chain = self.state.cert_signer.as_ref().map(|cs| cs.chain.clone());
        let certificate_chains: Vec<_> = all_signers.iter().map(|cs| cs.chain.clone()).collect();

        for entry in &mut available {
            let fingerprint = crate::signing::NarInfoSigner::fingerprint(
                &entry.store_path,
                &entry.nar_hash,
                entry.nar_size,
                &entry.references,
            );
            // Sign with each cert signer and collect all signatures.
            let mut cert_sigs = Vec::new();
            for cs in &all_signers {
                cert_sigs.push(cs.sign(&fingerprint));
            }
            // Backward compat: set the singular field from the primary signer.
            entry.cert_signature = cert_sigs.first().cloned();
            entry.cert_signatures = cert_sigs;
        }

        // Build threshold policy if configured.
        let threshold_policy = if self.state.signing_threshold > 0 {
            let authorized_certs = all_signers
                .iter()
                .filter_map(|cs| cs.chain.signing_cert.clone())
                .collect();
            Some(ekapkgs_protocol::ekapkgs::v1::ThresholdPolicy {
                threshold: self.state.signing_threshold,
                authorized_certs,
            })
        } else {
            None
        };

        // Record accesses for GC tracking.
        if let Some(ref tracker) = self.state.gc_tracker {
            for entry in &available {
                if let Some(hash) = entry
                    .store_path
                    .rsplit('/')
                    .next()
                    .and_then(|b| b.split('-').next())
                {
                    tracker.record_access(hash);
                }
            }
        }

        // Build download plan: topological sort by references.
        let download_plan = build_download_plan(&available, &have_set);

        // If client supports CAS and backend has CAS data, include path mappings.
        let ca_path_mappings = if req.supports_cas && self.state.storage.supports_cas() {
            available
                .iter()
                .filter_map(|entry| {
                    let hash = entry
                        .store_path
                        .rsplit('/')
                        .next()
                        .and_then(|b| b.split('-').next())?;
                    let root_bytes = self.state.storage.get_cas_root(hash).ok()??;
                    let root_node = prost::Message::decode(root_bytes.as_slice()).ok()?;
                    Some(CaPathMapping {
                        store_path_hash: hash.to_owned(),
                        root_node: Some(root_node),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        self.state
            .metrics
            .negotiate_paths_available
            .with_label_values(&[])
            .observe(available.len() as f64);

        // Compute delta transfers: for each available path, check if the client
        // has an older version of the same package that can serve as a delta base.
        compute_deltas(
            Arc::clone(&self.state),
            &req.have,
            &mut available,
            &mut total_download_size,
        )
        .await;

        Ok(Response::new(NegotiateResponse {
            available,
            unavailable,
            certificate_chain,
            certificate_chains,
            threshold_policy,
            download_plan: Some(download_plan),
            total_download_size,
            total_nar_size,
            ca_path_mappings,
        }))
    }

    async fn negotiate_chunks(
        &self,
        request: Request<ChunkNegotiateRequest>,
    ) -> Result<Response<ChunkNegotiateResponse>, Status> {
        if !self.state.storage.supports_cas() {
            return Err(Status::unimplemented("CAS storage not configured"));
        }

        let req = request.into_inner();

        // Cap request sizes to prevent excessive server-side processing.
        const MAX_CHUNK_WANT: usize = 10_000;
        const MAX_CHUNK_HAVE: usize = 10_000;
        const MAX_HAVE_CHUNKS: usize = 500_000;
        if req.want.len() > MAX_CHUNK_WANT {
            return Err(Status::invalid_argument(format!(
                "too many want entries (max {MAX_CHUNK_WANT})"
            )));
        }
        if req.have.len() > MAX_CHUNK_HAVE {
            return Err(Status::invalid_argument(format!(
                "too many have entries (max {MAX_CHUNK_HAVE})"
            )));
        }
        if req.have_chunks.len() > MAX_HAVE_CHUNKS {
            return Err(Status::invalid_argument(format!(
                "too many have_chunks entries (max {MAX_HAVE_CHUNKS})"
            )));
        }

        // Bound how many requests build their have-set and response at once.
        let Ok(_permit) = self.state.chunk_negotiate_semaphore.acquire().await else {
            return Err(Status::unavailable("server shutting down"));
        };

        // Build the chunk membership check from either bloom filter or flat list.
        let have_check = if !req.have_chunks_bloom.is_empty() {
            // Client sent a compact bloom filter.
            const MAX_BLOOM_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
            if req.have_chunks_bloom.len() > MAX_BLOOM_BYTES {
                return Err(Status::invalid_argument(format!(
                    "bloom filter too large ({} bytes, max {MAX_BLOOM_BYTES})",
                    req.have_chunks_bloom.len()
                )));
            }
            let bf = ekapkgs_nix::bloom::BloomFilter::from_bytes(
                &req.have_chunks_bloom,
                req.bloom_num_hashes,
            );
            crate::storage::castore::ChunkHaveCheck::Bloom(bf)
        } else {
            // Client sent a flat list of digests.
            let set: std::collections::HashSet<[u8; 32]> = req
                .have_chunks
                .iter()
                .filter_map(|d| d.digest.as_slice().try_into().ok())
                .collect();
            crate::storage::castore::ChunkHaveCheck::Exact(set)
        };

        let mut path_mappings = Vec::new();
        let mut unavailable = Vec::new();

        // Collect root nodes for each wanted path.
        let mut want_hashes = Vec::new();
        for hash in &req.want {
            match self.state.storage.get_cas_root(hash) {
                Ok(Some(root_bytes)) => {
                    if let Ok(root_node) = prost::Message::decode(root_bytes.as_slice()) {
                        path_mappings.push(CaPathMapping {
                            store_path_hash: hash.clone(),
                            root_node: Some(root_node),
                        });
                        want_hashes.push(hash.as_str());
                    } else {
                        unavailable.push(hash.clone());
                    }
                },
                Ok(None) => unavailable.push(hash.clone()),
                Err(e) => {
                    tracing::warn!("Failed to query CAS root for {hash}: {e}");
                    unavailable.push(hash.clone());
                },
            }
        }

        // Walk the Merkle trees in a single pass to find missing chunks and
        // collect directory/file metadata needed for client-side NAR reassembly.
        // Offloaded to the blocking pool since tree walks do heavy SQLite I/O.
        let (missing_chunks, directories, file_chunk_mappings) =
            if self.state.storage.supports_cas() {
                let state = Arc::clone(&self.state);
                let want_owned: Vec<String> = want_hashes.into_iter().map(String::from).collect();
                let walk_result = tokio::task::spawn_blocking(move || {
                    let castore = state
                        .storage
                        .as_any()
                        .downcast_ref::<crate::storage::castore::CastoreBackend>()
                        .expect("supports_cas but not CastoreBackend");
                    let want_refs: Vec<&str> = want_owned.iter().map(String::as_str).collect();
                    castore.walk_cas_trees(&want_refs, &have_check)
                })
                .await
                .map_err(|e| Status::internal(format!("spawn_blocking join: {e}")))?
                .map_err(|e| Status::internal(format!("CAS tree walk failed: {e}")))?;

                let (chunks, dirs_raw, file_maps_raw) = walk_result;

                let missing: Vec<ChunkDownload> = chunks
                    .into_iter()
                    .map(|cm| {
                        let hex = cm
                            .digest
                            .as_ref()
                            .map(|d| {
                                d.digest
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<String>()
                            })
                            .unwrap_or_default();
                        ChunkDownload {
                            digest: cm.digest,
                            size: cm.size,
                            url: format!("cas/chunk/{hex}"),
                        }
                    })
                    .collect();

                let dirs = dirs_raw
                    .into_iter()
                    .map(|(digest, dir)| CaDirectoryData {
                        digest: Some(B3Digest {
                            digest: digest.to_vec(),
                        }),
                        directory: Some(dir),
                    })
                    .collect();

                let mappings = file_maps_raw
                    .into_iter()
                    .map(|(file_digest, chunks)| FileChunkMapping {
                        file_digest: Some(B3Digest {
                            digest: file_digest.to_vec(),
                        }),
                        chunks: chunks
                            .into_iter()
                            .map(|(chunk_digest, chunk_size)| ChunkMeta {
                                digest: Some(B3Digest {
                                    digest: chunk_digest.to_vec(),
                                }),
                                size: chunk_size,
                            })
                            .collect(),
                    })
                    .collect();

                (missing, dirs, mappings)
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };

        let total_chunk_size: u64 = missing_chunks.iter().map(|c| c.size).sum();

        // Record accesses for GC tracking on successful chunk negotiations.
        if let Some(ref tracker) = self.state.gc_tracker {
            for mapping in &path_mappings {
                tracker.record_access(&mapping.store_path_hash);
            }
        }

        Ok(Response::new(ChunkNegotiateResponse {
            path_mappings,
            missing_chunks,
            unavailable,
            total_chunk_size,
            directories,
            file_chunk_mappings,
        }))
    }

    async fn stream_nars(
        &self,
        request: Request<StreamNarsRequest>,
    ) -> Result<Response<Self::StreamNarsStream>, Status> {
        let req = request.into_inner();
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            for hash in req.path_hashes {
                // Acquire a NAR semaphore permit to bound memory from
                // concurrent NAR materializations.
                let Ok(permit) = state.nar_semaphore.clone().acquire_owned().await else {
                    return; // server shutting down
                };

                // Check for a cached delta first (small, already in memory).
                let delta = state.delta_cache.get_for_target(&hash);
                if let Some(delta_data) = delta {
                    drop(permit);
                    send_nar_chunks(&tx, &hash, &delta_data, true).await;
                    if let Some(ref tracker) = state.gc_tracker {
                        tracker.record_access(&hash);
                    }
                    continue;
                }

                // Resolve narinfo to get the NAR URL and size.
                let st = Arc::clone(&state);
                let h = hash.clone();
                let info = tokio::task::spawn_blocking(move || {
                    st.storage
                        .get_narinfo(&h)
                        .map(|opt| opt.map(|ni| (ni.url, ni.nar_size)))
                })
                .await;

                let (nar_url, nar_size) = match info {
                    Ok(Ok(Some(pair))) => pair,
                    Ok(Ok(None)) => {
                        tracing::warn!("StreamNars: path {hash} not found, skipping");
                        continue;
                    },
                    Ok(Err(e)) => {
                        tracing::warn!("StreamNars: narinfo failed for {hash}: {e}");
                        continue;
                    },
                    Err(e) => {
                        tracing::warn!("StreamNars: join failed for {hash}: {e}");
                        continue;
                    },
                };

                // Stream the NAR through a tokio mpsc channel — only one
                // file's worth of data is in memory at a time.
                let (nar_tx, mut nar_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);

                let st = Arc::clone(&state);
                let nar_url_clone = nar_url.clone();
                let h2 = hash.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit; // keep permit alive during write
                    // Write NAR chunks into a ChannelWriter backed by
                    // blocking_send on the tokio mpsc sender.
                    let mut writer = TokioChannelWriter::new(NAR_CHUNK_SIZE, nar_tx);
                    let mut bw = std::io::BufWriter::with_capacity(NAR_CHUNK_SIZE, &mut writer);
                    match st.storage.write_nar_to(&nar_url_clone, &mut bw) {
                        Ok(true) => {
                            let _ = std::io::Write::flush(&mut bw);
                            drop(bw);
                            writer.flush_final();
                        },
                        Ok(false) => {
                            tracing::warn!("StreamNars: NAR not found for {h2}");
                        },
                        Err(e) => {
                            tracing::error!("StreamNars: stream failed for {h2}: {e}");
                        },
                    }
                    // writer/nar_tx dropped → receiver sees closed.
                });

                // Receive chunks and forward as gRPC NarChunk messages.
                // Put file_size (from narinfo) on the first chunk so the
                // client can show progress.
                let mut first = true;
                while let Some(chunk_data) = nar_rx.recv().await {
                    let chunk = NarChunk {
                        path_hash: hash.clone(),
                        data: chunk_data,
                        last: false,
                        file_size: if first { nar_size } else { 0 },
                        is_delta: false,
                    };
                    first = false;
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }

                // Send terminal empty chunk to signal end of stream.
                let final_chunk = NarChunk {
                    path_hash: hash.clone(),
                    data: Vec::new(),
                    last: true,
                    file_size: 0,
                    is_delta: false,
                };
                if tx.send(Ok(final_chunk)).await.is_err() {
                    return;
                }

                if let Some(ref tracker) = state.gc_tracker {
                    tracker.record_access(&hash);
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn push_negotiate(
        &self,
        request: Request<PushNegotiateRequest>,
    ) -> Result<Response<PushNegotiateResponse>, Status> {
        if !self.state.storage.supports_cas() {
            return Err(Status::unimplemented("CAS storage not configured"));
        }

        let req = request.into_inner();

        // The existence checks below query SQLite once per chunk; run them on
        // the blocking pool so they never stall the async workers.
        // Returns `Ok(None)` when the path already exists, otherwise the
        // chunks the server is missing.
        let state = Arc::clone(&self.state);
        let checked = tokio::task::spawn_blocking(move || {
            let hash = &req.store_path_hash;

            // Check if the server already has this path.
            match state.storage.has_narinfo(hash) {
                Ok(true) => return Ok(None),
                Ok(false) => {},
                Err(e) => return Err(format!("failed to check narinfo for {hash}: {e}")),
            }

            // Check which of the client's chunks the server is missing.
            let mut missing = Vec::new();
            for digest in req
                .file_chunk_mappings
                .iter()
                .flat_map(|m| &m.chunks)
                .filter_map(|c| c.digest.as_ref())
            {
                let Ok(d) = <[u8; 32]>::try_from(digest.digest.as_slice()) else {
                    continue;
                };
                match state.storage.has_chunk(&d) {
                    Ok(true) => {},
                    Ok(false) | Err(_) => missing.push(digest.clone()),
                }
            }

            Ok(Some(missing))
        })
        .await
        .map_err(|e| Status::internal(format!("spawn_blocking join: {e}")))?
        .map_err(Status::internal)?;

        Ok(Response::new(match checked {
            None => PushNegotiateResponse {
                missing_chunks: Vec::new(),
                already_exists: true,
            },
            Some(missing) => PushNegotiateResponse {
                missing_chunks: missing,
                already_exists: false,
            },
        }))
    }

    async fn cache_status(
        &self,
        _request: Request<CacheStatusRequest>,
    ) -> Result<Response<CacheStatusResponse>, Status> {
        let storage = &self.state.storage;

        // Determine backend type and gather CAS-specific stats.
        let mut resp = CacheStatusResponse::default();

        if storage.supports_cas() {
            resp.backend = "castore".to_owned();
            if let Some(cas) = storage
                .as_any()
                .downcast_ref::<crate::storage::castore::CastoreBackend>()
            {
                let s = cas.cache_stats();
                resp.store_paths = s.paths;
                resp.total_nar_size = s.nar_size;
                resp.chunks = s.chunks;
                resp.chunk_bytes = s.chunk_bytes;
                resp.unique_files = s.unique_files;
                resp.total_file_chunk_refs = s.file_chunk_refs;
                resp.disk_bytes = s.disk_bytes;
                resp.inline_chunks = s.inline_chunks;
                resp.compressed_chunks = s.compressed_chunks;
                resp.pack_bytes = s.pack_bytes;
                resp.pack_dead_bytes = s.pack_dead_bytes;
                // Per-level fields (14-17) are deprecated; left at 0.
            }
        } else if storage
            .as_any()
            .downcast_ref::<crate::storage::nix_store::NixStoreBackend>()
            .is_some()
        {
            resp.backend = "nix-store".to_owned();
        } else {
            resp.backend = "filesystem".to_owned();
        }

        // Read GC metrics from prometheus counters.
        let metrics = &self.state.metrics;
        resp.gc_runs = metrics.gc_runs_total.get();
        resp.gc_paths_evicted = metrics.gc_paths_evicted_total.get();
        resp.gc_bytes_freed = metrics.gc_bytes_freed_total.get();

        resp.gc = Some(gc_status(&self.state, &resp).await);
        resp.memory = Some(memory_stats(&self.state));

        Ok(Response::new(resp))
    }

    async fn cache_history(
        &self,
        _request: Request<CacheHistoryRequest>,
    ) -> Result<Response<CacheHistoryResponse>, Status> {
        let db_path = self
            .state
            .history_db_path
            .as_ref()
            .ok_or_else(|| Status::unavailable("no history available for this backend"))?;

        let db_path = db_path.clone();
        let snapshots =
            tokio::task::spawn_blocking(move || crate::history::read_snapshots(&db_path))
                .await
                .map_err(|e| Status::internal(format!("join error: {e}")))?
                .map_err(|e| Status::internal(format!("history read failed: {e}")))?;

        let proto_snapshots: Vec<CacheHistorySnapshot> = snapshots
            .into_iter()
            .map(|s| CacheHistorySnapshot {
                timestamp: s.timestamp,
                backend: s.backend,
                store_paths: s.store_paths,
                total_nar_size: s.total_nar_size,
                chunks: s.chunks,
                chunk_bytes: s.chunk_bytes,
                unique_files: s.unique_files,
                total_file_chunk_refs: s.total_file_chunk_refs,
                disk_bytes: s.disk_bytes,
                inline_chunks: s.inline_chunks,
                compressed_chunks: s.compressed_chunks,
                gc_runs: s.gc_runs,
                gc_paths_evicted: s.gc_paths_evicted,
                gc_bytes_freed: s.gc_bytes_freed,
            })
            .collect();

        Ok(Response::new(CacheHistoryResponse {
            snapshots: proto_snapshots,
        }))
    }
}

/// GC configuration, the state at its last check, and evictions over the
/// last day and week.
async fn gc_status(state: &AppState, resp: &CacheStatusResponse) -> GcStatus {
    let Some(tracker) = &state.gc_tracker else {
        return GcStatus::default();
    };
    let config = tracker.config();
    let st = tracker.state();
    let mut out = GcStatus {
        enabled: true,
        max_size: config.max_size,
        target_size: config.target_size,
        interval_secs: config.gc_interval.as_secs(),
        size_measure: tracker.size_measure().to_owned(),
        current_size: st.current_size.unwrap_or(0),
        last_check_unix: st.last_check_unix.unwrap_or(0),
        blocked_reason: st.blocked_reason.unwrap_or_default(),
        last_error: st.last_error.unwrap_or_default(),
        ..GcStatus::default()
    };
    if let Some(run) = st.last_run {
        out.last_run_unix = run.finished_unix;
        out.last_run_duration_ms = run.duration.as_millis() as u64;
        out.last_run_paths_evicted = run.paths_evicted;
        out.last_run_bytes_freed = run.bytes_freed;
        out.last_run_size_before = run.size_before;
        out.last_run_size_after = run.size_after;
    }

    if let Some(db_path) = state.history_db_path.clone() {
        let current = (resp.gc_bytes_freed, resp.gc_paths_evicted);
        let windows = tokio::task::spawn_blocking(move || {
            let mut points = crate::history::read_gc_counters(&db_path)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            points.push((now, current.0, current.1));
            Ok::<_, color_eyre::Report>((
                crate::history::freed_in_window(&points, now, 24 * 3600),
                crate::history::freed_in_window(&points, now, 7 * 24 * 3600),
            ))
        })
        .await;
        match windows {
            Ok(Ok((day, week))) => {
                out.bytes_freed_24h = day.bytes;
                out.bytes_freed_24h_covered_secs = day.covered_secs;
                out.bytes_freed_7d = week.bytes;
                out.bytes_freed_7d_covered_secs = week.covered_secs;
                out.paths_evicted_7d = week.paths;
            },
            Ok(Err(e)) => tracing::warn!("CacheStatus: reading GC history failed: {e}"),
            Err(e) => tracing::warn!("CacheStatus: GC history task failed: {e}"),
        }
    }

    out
}

/// Process memory totals plus the sizes of the server's large in-memory
/// structures.
fn memory_stats(state: &AppState) -> MemoryStats {
    use crate::memstats::{ProcessMemory, component, limit};

    let process = ProcessMemory::read();
    let mut components = Vec::new();

    if let Some(cas) = state
        .storage
        .as_any()
        .downcast_ref::<crate::storage::castore::CastoreBackend>()
    {
        components.extend(cas.memory_components());
    }

    let (entries, bytes) = state.narinfo_cache.usage();
    components.push(component(
        "narinfo cache",
        bytes,
        entries,
        format!("capacity {}", crate::NARINFO_CACHE_CAPACITY),
    ));
    let (entries, bytes) = state.delta_cache.usage();
    components.push(component(
        "delta cache",
        bytes,
        entries,
        format!(
            "capacity {}",
            ekapkgs_ui::format::format_bytes(crate::DELTA_CACHE_MAX_BYTES as u64)
        ),
    ));

    // Downloads and uploads are streamed, so each in-flight transfer holds
    // only a few buffers. Their sizes aren't tracked; only counts are shown.
    for (name, sem, total, each) in [
        (
            "in-flight NAR serves",
            &state.nar_semaphore,
            crate::NAR_PERMITS,
            "streamed, under 1 MiB each",
        ),
        (
            "in-flight uploads",
            &state.push_semaphore,
            crate::PUSH_PERMITS,
            "streamed, a few MiB each",
        ),
    ] {
        let in_use = total.saturating_sub(sem.available_permits()) as u64;
        components.push(limit(
            name,
            0,
            in_use,
            format!("{in_use} of {total} in use; {each}"),
        ));
    }
    // Their bodies are spooled to disk, not memory; shown here so a backlog
    // is visible next to the in-flight uploads.
    let queue = &state.upload_queue;
    let fb = ekapkgs_ui::format::format_bytes;
    components.push(limit(
        "queued uploads",
        0,
        queue.queued() as u64,
        format!(
            "waiting for an upload slot; {} of {} spooled to disk",
            fb(queue.spooled_bytes()),
            fb(queue.spool_limit())
        ),
    ));

    let allocator = crate::memstats::AllocatorMemory::read().map(|a| AllocatorStats {
        name: "jemalloc".to_owned(),
        allocated_bytes: a.allocated,
        active_bytes: a.active,
        metadata_bytes: a.metadata,
        resident_bytes: a.resident,
        retained_bytes: a.retained,
    });

    MemoryStats {
        rss_bytes: process.rss,
        rss_anon_bytes: process.rss_anon,
        rss_file_bytes: process.rss_file,
        peak_rss_bytes: process.peak_rss,
        components,
        allocator,
    }
}

/// Expand a set of store path hashes into their full transitive runtime closure
/// by following narinfo references. Excludes hashes already in `have`.
///
/// Uses BFS with a visited set to avoid cycles and redundant queries.
fn expand_closure_hashes(
    seeds: &[String],
    have: &HashSet<&str>,
    state: &Arc<AppState>,
) -> Vec<String> {
    const MAX_CLOSURE_SIZE: usize = 50_000;

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut result: Vec<String> = Vec::new();

    // Seed the BFS with the initial want hashes.
    for hash in seeds {
        if !have.contains(hash.as_str()) && visited.insert(hash.clone()) {
            queue.push_back(hash.clone());
        }
    }

    while let Some(hash) = queue.pop_front() {
        if result.len() >= MAX_CLOSURE_SIZE {
            tracing::warn!("Closure expansion capped at {MAX_CLOSURE_SIZE} paths");
            break;
        }

        // Query narinfo for this hash to discover its references.
        let references = match state.storage.get_narinfo(&hash) {
            Ok(Some(ni)) => ni.references,
            Ok(None) | Err(_) => {
                // Path not on this server — still include the hash so it
                // shows up as unavailable in the response.
                result.push(hash);
                continue;
            },
        };

        result.push(hash);

        // Enqueue referenced hashes not already visited or in `have`.
        for ref_path in &references {
            let ref_hash = ref_path
                .rsplit('/')
                .next()
                .and_then(|b| b.split('-').next())
                .unwrap_or(ref_path);
            if !have.contains(ref_hash) && visited.insert(ref_hash.to_owned()) {
                queue.push_back(ref_hash.to_owned());
            }
        }
    }

    result
}

/// Build a topologically-sorted download plan.
///
/// Paths are grouped into batches. Within each batch, paths can be downloaded
/// in parallel. Batches must be processed in order (dependencies before
/// dependents).
fn build_download_plan(entries: &[PathManifestEntry], have: &HashSet<&str>) -> DownloadPlan {
    // Track which paths have been assigned to a batch.
    let mut assigned: HashSet<usize> = HashSet::new();
    // Track which hashes are "resolved" (available for dependents).
    let mut resolved: HashSet<String> = have.iter().map(|s| (*s).to_owned()).collect();

    let mut batches = Vec::new();

    // Iteratively find paths whose references are all resolved.
    loop {
        let mut batch_paths = Vec::new();

        for (i, entry) in entries.iter().enumerate() {
            if assigned.contains(&i) {
                continue;
            }

            // Check if all references are resolved.
            let all_resolved = entry.references.iter().all(|r| {
                let ref_hash = r.rsplit('/').next().and_then(|b| b.split('-').next());
                match ref_hash {
                    Some(h) => resolved.contains(h),
                    None => true,
                }
            });

            if all_resolved {
                let hash = entry
                    .store_path
                    .rsplit('/')
                    .next()
                    .and_then(|b| b.split('-').next())
                    .unwrap_or("")
                    .to_owned();
                batch_paths.push(hash);
                assigned.insert(i);
            }
        }

        if batch_paths.is_empty() {
            // Remaining paths have circular deps or missing refs — dump them all.
            for (i, entry) in entries.iter().enumerate() {
                if !assigned.contains(&i) {
                    let hash = entry
                        .store_path
                        .rsplit('/')
                        .next()
                        .and_then(|b| b.split('-').next())
                        .unwrap_or("")
                        .to_owned();
                    batch_paths.push(hash);
                }
            }
            if !batch_paths.is_empty() {
                batches.push(DownloadBatch {
                    paths: batch_paths,
                    priority: batches.len() as u32,
                });
            }
            break;
        }

        // Mark batch paths as resolved for the next iteration.
        for h in &batch_paths {
            resolved.insert(h.clone());
        }

        batches.push(DownloadBatch {
            paths: batch_paths,
            priority: batches.len() as u32,
        });

        if assigned.len() == entries.len() {
            break;
        }
    }

    DownloadPlan { batches }
}

/// Maximum delta-to-full ratio: only offer a delta if it's smaller than this
/// fraction of the full NAR size.
const DELTA_MAX_RATIO: f64 = 0.80;

/// Maximum number of delta computations per negotiate request to bound
/// CPU and memory usage from untrusted clients.
const MAX_DELTAS_PER_REQUEST: usize = 32;

/// Maximum NAR size eligible for delta computation (64 MiB).
/// Loading two NARs for delta computation is O(2 * nar_size) memory;
/// skipping large NARs prevents OOM from packages like chromium.
const DELTA_MAX_NAR_SIZE: u64 = 64 * 1024 * 1024;

/// Result of a single delta computation task.
struct DeltaResult {
    /// Index into the `available` slice for this entry.
    idx: usize,
    base_hash: String,
    target_hash: String,
    delta: Vec<u8>,
    file_size: u64,
}

/// Scan available paths for delta transfer opportunities against the client's
/// `have` set. For each match, compress the new NAR using the old NAR as a zstd
/// dictionary and store the result in the delta cache.
///
/// Delta computations run in parallel on the blocking pool, gated by a
/// semaphore to cap concurrent memory usage. Cache insertion is serialized
/// after all tasks complete.
async fn compute_deltas(
    state: Arc<crate::AppState>,
    have_hashes: &[String],
    available: &mut [PathManifestEntry],
    total_download_size: &mut u64,
) {
    // Build have_by_pname on the blocking pool to avoid blocking the async
    // runtime during DB I/O.
    let state_ref = Arc::clone(&state);
    let have_hashes_owned: Vec<String> = have_hashes.to_vec();
    let have_by_pname: HashMap<String, (String, String, u64)> =
        match tokio::task::spawn_blocking(move || {
            let mut map: HashMap<String, (String, String, u64)> = HashMap::new();
            for hash in &have_hashes_owned {
                if let Ok(Some(ni)) = state_ref.storage.get_narinfo(hash) {
                    if let Some(pname) = extract_pname(&ni.store_path) {
                        map.insert(pname, (hash.clone(), ni.store_path.clone(), ni.nar_size));
                    }
                }
            }
            map
        })
        .await
        {
            Ok(map) => map,
            Err(_) => return,
        };

    if have_by_pname.is_empty() {
        return;
    }

    // Collect candidates: entries that have a matching pname in the have set,
    // pass size gates, and aren't self-deltas.
    struct DeltaCandidate {
        idx: usize,
        base_hash: String,
        target_hash: String,
        target_url: String,
        file_size: u64,
        store_path: String,
    }

    let mut candidates = Vec::new();
    for (idx, entry) in available.iter().enumerate() {
        if candidates.len() >= MAX_DELTAS_PER_REQUEST {
            break;
        }
        let Some(target_pname) = extract_pname(&entry.store_path) else {
            continue;
        };

        let Some((base_hash, _base_store_path, base_nar_size)) = have_by_pname.get(&target_pname)
        else {
            continue;
        };

        let target_hash = entry
            .store_path
            .rsplit('/')
            .next()
            .and_then(|b| b.split('-').next())
            .unwrap_or("")
            .to_owned();

        // Don't delta against ourselves.
        if *base_hash == target_hash {
            continue;
        }

        // Skip large NARs — gate on both base and target sizes.
        if entry.nar_size > DELTA_MAX_NAR_SIZE || *base_nar_size > DELTA_MAX_NAR_SIZE {
            continue;
        }

        candidates.push(DeltaCandidate {
            idx,
            base_hash: base_hash.clone(),
            target_hash,
            target_url: entry.url.clone(),
            file_size: entry.file_size,
            store_path: entry.store_path.clone(),
        });
    }

    if candidates.is_empty() {
        return;
    }

    // Compute deltas in parallel using spawn_blocking, gated by the
    // server-wide delta semaphore so concurrent negotiate requests share the
    // same memory budget. Candidates that find no free permit are skipped.
    let semaphore = Arc::clone(&state.delta_semaphore);
    let mut handles = Vec::with_capacity(candidates.len());

    for candidate in candidates {
        let sem = Arc::clone(&semaphore);
        let st = Arc::clone(&state);

        let handle = tokio::task::spawn_blocking(move || {
            // Acquire the semaphore to bound total concurrent delta memory.
            let Ok(_permit) = sem.try_acquire() else {
                return None;
            };

            let Ok(Some(base_nar)) = st
                .storage
                .get_nar(&format!("nar/{}.nar", candidate.base_hash))
            else {
                return None;
            };
            let Ok(Some(target_nar)) = st.storage.get_nar(&candidate.target_url) else {
                return None;
            };

            let delta = compress_with_dict(&target_nar, &base_nar)?;

            if !target_nar.is_empty()
                && (delta.len() as f64 / target_nar.len() as f64) < DELTA_MAX_RATIO
            {
                tracing::debug!(
                    "Delta available for {}: {} -> {} bytes (base: {})",
                    candidate.store_path,
                    candidate.file_size,
                    delta.len(),
                    candidate.base_hash,
                );
                Some(DeltaResult {
                    idx: candidate.idx,
                    base_hash: candidate.base_hash,
                    target_hash: candidate.target_hash,
                    delta,
                    file_size: candidate.file_size,
                })
            } else {
                None
            }
        });
        handles.push(handle);
    }

    // Collect results and apply to entries. Cache insertion is serialized here.
    for handle in handles {
        let Ok(Some(result)) = handle.await else {
            continue;
        };

        let entry = &mut available[result.idx];
        *total_download_size = total_download_size.saturating_sub(result.file_size);
        *total_download_size += result.delta.len() as u64;

        entry.delta_base_hash = result.base_hash.clone();
        entry.delta_url = format!("delta/{}/{}", result.base_hash, result.target_hash);
        entry.delta_size = result.delta.len() as u64;

        state
            .delta_cache
            .insert(result.base_hash, result.target_hash, result.delta);
    }
}

/// Extract the package name from a nix store path, stripping the hash prefix
/// and version suffix.
///
/// `/nix/store/abc123-firefox-131.0` → `"firefox"`
/// `/nix/store/xyz789-hello-2.12.1` → `"hello"`
pub fn extract_pname(store_path: &str) -> Option<String> {
    // Get the basename: "abc123-firefox-131.0"
    let basename = store_path.rsplit('/').next()?;
    // Strip the hash prefix: "firefox-131.0"
    let after_hash = basename.split_once('-').map(|(_, rest)| rest)?;
    // Strip version suffix: find the last segment that starts with a digit.
    // Walk from the end, stripping "-{version}" components.
    let parts: Vec<&str> = after_hash.split('-').collect();
    // Find where the version starts: last contiguous run of segments starting
    // with a digit.
    let mut pname_end = parts.len();
    for i in (0..parts.len()).rev() {
        if parts[i].starts_with(|c: char| c.is_ascii_digit()) {
            pname_end = i;
        } else {
            break;
        }
    }

    if pname_end == 0 {
        // Everything looks like a version — use the full name.
        return Some(after_hash.to_owned());
    }

    Some(parts[..pname_end].join("-"))
}

/// Compress `data` using `dict` as a zstd dictionary.
fn compress_with_dict(data: &[u8], dict: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut encoder = zstd::Encoder::with_dictionary(Vec::new(), 3, dict).ok()?;
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

/// `Write` adapter that buffers into fixed-size chunks and sends each
/// completed block through a tokio mpsc sender using `blocking_send`.
///
/// Must only be called from a blocking context (e.g., `spawn_blocking`).
struct TokioChannelWriter {
    buf: Vec<u8>,
    chunk_size: usize,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl TokioChannelWriter {
    fn new(chunk_size: usize, tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            buf: Vec::with_capacity(chunk_size),
            chunk_size,
            tx,
        }
    }

    fn flush_final(&mut self) {
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            let _ = self.tx.blocking_send(chunk);
        }
    }
}

impl std::io::Write for TokioChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut written = 0;
        while written < data.len() {
            let space = self.chunk_size - self.buf.len();
            let n = space.min(data.len() - written);
            self.buf.extend_from_slice(&data[written..written + n]);
            written += n;

            if self.buf.len() >= self.chunk_size {
                let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_size));
                self.tx.blocking_send(chunk).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "receiver dropped")
                })?;
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Send pre-buffered data as gRPC NarChunk messages (used for deltas).
async fn send_nar_chunks(
    tx: &tokio::sync::mpsc::Sender<Result<NarChunk, Status>>,
    hash: &str,
    data: &[u8],
    is_delta: bool,
) {
    let total = data.len();
    let mut offset = 0;
    let mut first = true;

    while offset < total {
        let end = (offset + NAR_CHUNK_SIZE).min(total);
        let last = end == total;

        let chunk = NarChunk {
            path_hash: hash.to_owned(),
            data: data[offset..end].to_vec(),
            last,
            file_size: if first { total as u64 } else { 0 },
            is_delta,
        };
        first = false;
        offset = end;

        if tx.send(Ok(chunk)).await.is_err() {
            return;
        }
    }

    if total == 0 {
        let chunk = NarChunk {
            path_hash: hash.to_owned(),
            data: Vec::new(),
            last: true,
            file_size: 0,
            is_delta,
        };
        let _ = tx.send(Ok(chunk)).await;
    }
}

/// Decompress `data` that was compressed with `dict` as a zstd dictionary.
#[cfg(test)]
fn decompress_with_dict(data: &[u8], dict: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut decoder = zstd::Decoder::with_dictionary(data, dict).ok()?;
    let mut result = Vec::new();
    decoder.read_to_end(&mut result).ok()?;
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_pname_simple() {
        assert_eq!(
            extract_pname("/nix/store/abc123-hello-2.12.1"),
            Some("hello".to_owned())
        );
    }

    #[test]
    fn test_extract_pname_multi_part() {
        assert_eq!(
            extract_pname("/nix/store/abc123-firefox-esr-131.0"),
            Some("firefox-esr".to_owned())
        );
    }

    #[test]
    fn test_extract_pname_no_version() {
        assert_eq!(
            extract_pname("/nix/store/abc123-glibc-2.39"),
            Some("glibc".to_owned())
        );
    }

    #[test]
    fn test_extract_pname_complex_version() {
        assert_eq!(
            extract_pname("/nix/store/abc123-python3-3.12.4"),
            Some("python3".to_owned())
        );
    }

    #[test]
    fn test_extract_pname_date_version() {
        assert_eq!(
            extract_pname("/nix/store/abc123-nix-2.24.0pre20240801"),
            Some("nix".to_owned())
        );
    }

    #[test]
    fn test_delta_compress_decompress_roundtrip() {
        let base = b"hello world, this is the base NAR content with lots of data that is shared";
        let target =
            b"hello world, this is the updated NAR content with lots of data that is shared";

        let delta = super::compress_with_dict(target, base).unwrap();
        let reconstructed = super::decompress_with_dict(&delta, base).unwrap();

        assert_eq!(reconstructed, target.to_vec());
    }
}
