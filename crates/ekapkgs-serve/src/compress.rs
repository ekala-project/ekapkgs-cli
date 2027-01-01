//! The offline `compress-chunks` subcommand for castore databases.

use crate::storage;

pub(crate) fn cmd_compress_chunks(
    path: &std::path::Path,
    jobs: usize,
    dry_run: bool,
) -> color_eyre::Result<()> {
    use std::io::Write;

    use ekapkgs_ui::format::format_bytes;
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
        /// Chunk recompressed at the target level. Outside a dry run, `temp`
        /// holds the new data next to `final_path`; dropping it deletes it.
        Recompressed {
            digest: [u8; 32],
            temp: Option<tempfile::TempPath>,
            final_path: std::path::PathBuf,
            new_size: u64,
            old_size: u64,
        },
        /// Target level was not smaller — mark at target level anyway.
        AlreadyOptimal { digest: [u8; 32], size: u64 },
        /// Chunk file was missing or errored — skip.
        Skipped,
    }

    let mut recompressed_count = 0u64;
    let mut optimal_count = 0u64;
    let mut bytes_saved = 0u64;
    let mut bytes_processed = 0u64;
    let mut processed = 0u64;

    let chunk_path_fn = |digest: &[u8; 32]| -> std::path::PathBuf {
        path.join(ekapkgs_nix::decompose::chunk_rel_path(
            &data_encoding::HEXLOWER.encode(digest),
        ))
    };

    // Process chunks in batches. Workers do I/O and compression in parallel,
    // then the main thread replaces the files and flushes DB updates in a
    // single transaction per batch.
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

                    let Ok(raw) = zstd::bulk::decompress(
                        &compressed_old,
                        ekapkgs_nix::decompose::CHUNK_MAX as usize * 2,
                    ) else {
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
                                temp: None,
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
                        ChunkResult::Recompressed {
                            digest: *digest,
                            temp: Some(tmp.into_temp_path()),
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

        // Main thread: move the recompressed files into place, then record
        // the ones that were replaced. A row is only updated once its file
        // holds the new data.
        let mut updates: Vec<([u8; 32], u64)> = Vec::with_capacity(results.len());
        for result in results {
            match result {
                ChunkResult::Recompressed {
                    digest,
                    temp,
                    final_path,
                    new_size,
                    old_size,
                } => {
                    if let Some(temp) = temp {
                        if let Err(e) = temp.persist(&final_path) {
                            tracing::warn!(
                                "failed to replace {}: {}; leaving it as it was",
                                final_path.display(),
                                e.error
                            );
                            processed += 1;
                            continue;
                        }
                        updates.push((digest, new_size));
                    }
                    recompressed_count += 1;
                    bytes_saved += old_size - new_size;
                    bytes_processed += old_size;
                },
                ChunkResult::AlreadyOptimal { digest, size } => {
                    if !dry_run {
                        updates.push((digest, size));
                    }
                    optimal_count += 1;
                    bytes_processed += size;
                },
                ChunkResult::Skipped => {},
            }
            processed += 1;
        }

        if !updates.is_empty() {
            let tx = conn.unchecked_transaction()?;
            {
                let mut update = tx.prepare_cached(
                    "UPDATE chunks SET zstd_level = ?3, disk_size = ?1 WHERE digest = ?2",
                )?;
                for (digest, disk_size) in &updates {
                    update.execute(params![*disk_size as i64, digest.as_slice(), TARGET_LEVEL])?;
                }
            }
            tx.commit()?;
        }

        let (p, bp, bs) = (processed, bytes_processed, bytes_saved);
        if p % 10_000 < BATCH_SIZE as u64 {
            let ratio = if bp > 0 {
                (bs as f64 / bp as f64) * 100.0
            } else {
                0.0
            };
            tracing::info!(
                "Progress: {p}/{total} — {} processed, {} saved ({ratio:.1}%)",
                format_bytes(bp),
                format_bytes(bs),
            );
        }
    }

    let (bp, bs) = (bytes_processed, bytes_saved);
    let ratio = if bp > 0 {
        (bs as f64 / bp as f64) * 100.0
    } else {
        0.0
    };
    tracing::info!(
        "{}Done: {recompressed_count} recompressed, {optimal_count} already optimal",
        if dry_run { "Dry run " } else { "" },
    );
    tracing::info!(
        "Space saved: {} of {} ({ratio:.1}%)",
        format_bytes(bs),
        format_bytes(bp),
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};

    use super::*;

    #[test]
    fn compress_chunks_replaces_files_before_updating_rows() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        // Create a current-schema database.
        drop(
            storage::castore::CastoreBackend::new(
                root.to_path_buf(),
                storage::castore::ChunkCompressionConfig::default(),
                false,
            )
            .unwrap(),
        );

        let raw: Vec<u8> = (0..2500)
            .map(|i| format!("line {i} of some very compressible text\n"))
            .collect::<String>()
            .into_bytes();
        let digest = *blake3::hash(&raw).as_bytes();
        let old = zstd::bulk::compress(&raw, -5).unwrap();
        let file = root.join(ekapkgs_nix::decompose::chunk_rel_path(
            &data_encoding::HEXLOWER.encode(&digest),
        ));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &old).unwrap();
        let conn = Connection::open(root.join("castore.db")).unwrap();
        conn.execute(
            "INSERT INTO chunks (digest, size, zstd_level, disk_size) VALUES (?1, ?2, -5, ?3)",
            params![digest.as_slice(), raw.len() as i64, old.len() as i64],
        )
        .unwrap();
        let row = |conn: &Connection| -> (i32, i64) {
            conn.query_row(
                "SELECT zstd_level, disk_size FROM chunks WHERE digest = ?1",
                params![digest.as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };

        // A dry run changes nothing.
        cmd_compress_chunks(root, 1, true).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), old);
        assert_eq!(row(&conn), (-5, old.len() as i64));

        cmd_compress_chunks(root, 1, false).unwrap();
        let new = std::fs::read(&file).unwrap();
        assert!(new.len() < old.len(), "the chunk file was not replaced");
        assert_eq!(zstd::bulk::decompress(&new, raw.len()).unwrap(), raw);
        assert_eq!(row(&conn), (3, new.len() as i64));
        // No temporary files are left behind.
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );
    }
}
