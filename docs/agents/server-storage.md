# Server Storage Backends

## Backends

- **filesystem** — cache directory with `{hash}.narinfo` + `nar/` files, LRU garbage collection
- **nix-store** — serves directly from `/nix/store` via the nix daemon
- **castore** — content-addressed chunk store with file-level deduplication (see below)

## Content-Addressed Store (`castore` backend)

The `castore` storage backend decomposes NARs into a content-addressed Merkle tree of blake3-hashed chunks, enabling file-level deduplication across store paths. Two packages sharing identical files store those files' chunks only once.

### On-disk layout

```
{root}/
  chunks/{hex[0..4]}/{hex}.chunk   — FastCDC blob chunks of 1 KiB or more (16K-256K, 64K avg)
  packs/pack-NNNNNN.dat            — chunks under 1 KiB, appended as records
  castore.db                       — SQLite metadata (WAL mode)
  castore.db.recover-from          — present while a background copy is pending (see below)
```

### Pack files (`storage/pack.rs`)

Chunks smaller than `INLINE_THRESHOLD` (1 KiB) are appended to pack files instead of being stored in SQLite, so the database holds only metadata. Each record is `digest (32) | len (u32 LE) | data`, after an 8-byte `EKPACK01` header.

- Reads verify the stored digest, length and blake3 of the data; a damaged or torn record reads as a missing chunk.
- Each process start writes to a new pack (never after a possibly torn tail). Packs rotate at 1 GiB.
- Writers must call `PackStore::sync()` before committing rows that point into a pack (`put_nar`, `store_chunk`, recovery batches do).
- Packs are never rewritten: chunks evicted by GC leave dead bytes. There is no compaction yet.

### SQLite schema (castore.db, `SCHEMA_VERSION` = 2)

- `cas_paths` — maps store path hash → root CaNode (protobuf), narinfo metadata, `last_access` for GC
- `chunks` (`WITHOUT ROWID`) — chunk digest → size, `zstd_level`, `disk_size`, and `pack_id`/`pack_offset` for packed chunks
- `file_chunks` (`WITHOUT ROWID`) — file digest → ordered list of (chunk_digest, chunk_size) pairs
- `path_files` (`WITHOUT ROWID`) — store path hash → file digests, for GC reference checks
- `directories` — directory digest → serialized CaDirectory protobuf
- `_meta` — `schema_version`, `clean_shutdown`

The GC-only indexes (`GC_INDEXES`) are created in `open_db`, not `create_tables`, so they can be skipped while a background copy is pending.

### Schema migration

v1 databases (small chunk data in `chunks.data`, rowid tables, no `schema_version`) are not upgraded in place. `open_db` renames the file to `castore.db.v1-<ts>`, starts a fresh v2 database, and the background copy (`spawn_recovery`, same as corruption recovery) moves the rows over, appending inline data to packs. The cache is partially populated until the copy finishes. The old file is kept; the log says when it can be deleted. Offline tools (`compress-chunks`) refuse to run on a v1 database (`require_current_schema`).

### WAL size

`journal_size_limit` (64 MiB) shrinks the WAL whenever it is reset, and `spawn_wal_maintenance` tries a `wal_checkpoint(TRUNCATE)` every 5 minutes, waiting at most 250 ms for readers. Automatic PASSIVE checkpoints alone can't reset the WAL while readers are active, which let it grow to several GB.

The process exits without dropping `CastoreBackend` (background threads hold `Arc`s), so SQLite never gets its close-time checkpoint. Two checkpoints cover that instead:

- **Shutdown:** `CastoreBackend::shutdown` (called from `on_shutdown`) sets `shutting_down`, interrupts the integrity check and pooled readers so their snapshots don't block the checkpoint, then runs `wal_checkpoint(TRUNCATE)`, waiting up to 10s, and closes the idle readers.
- **Startup:** `open_db` runs `checkpoint_leftover_wal` before anything else, when no readers exist yet, so a WAL left by a crash is always folded back in.

While starting, `ekapkgs-serve` sends systemd `EXTEND_TIMEOUT_USEC` every 10s until READY, so a slow database open isn't killed by `TimeoutStartSec`. Being killed there would leave the database unclean and make the next start slower.

### Ingest flow (`put_nar_from`)

Uploads are streamed: memory per upload is a few body frames plus one chunk, whatever the NAR's size. `PUT /nar` (`api/upload.rs`) forwards body frames through a bounded channel (`pump_body` → `ChannelReader`) to `StorageBackend::put_nar_from` on the blocking pool. `put_nar(data)` is a wrapper over the same path.

1. `parse_nar_stream` (`ekapkgs-nix/src/nar.rs`) reads the NAR incrementally and calls a `NarVisitor` (`CasIngest`) bottom-up. It rejects entry names that are empty, `.`, `..`, or contain `/` or NUL, and nesting deeper than 256.
   - **Files**: `fastcdc::v2020::StreamCDC` chunks the contents as they arrive (same cut points as in-memory `FastCDC`, so dedup is unaffected). `stage_chunk` writes each new chunk to a pack or chunk file right away, outside any transaction, and records only its row in `IngestRows`.
   - **Directories**: serialized as `CaDirectory` protobuf, keyed by blake3 digest
   - **Symlinks**: encoded directly in the CaNode tree
2. `HashingReader` computes the NAR's sha256 and size for the placeholder narinfo of a NAR uploaded before its narinfo.
3. `commit_ingest` takes the write lock and inserts all rows (chunks, file_chunks, path_files, directories, `cas_paths`) in one transaction. The lock is held only for the inserts, not for chunking, compression or network reads.

Chunks the store already had are not rewritten; `commit_ingest` re-checks their rows inside the transaction and fails the upload (the client retries) if GC evicted one in between. A chunk with no row is written fresh, replacing any orphan file from an earlier failed upload. Two concurrent uploads of the same small chunk can both append it to a pack; the extra record is dead bytes, like those GC leaves.

### Retrieval flow (`get_nar`)

1. Load root CaNode from `cas_paths`
2. Recursively reconstruct `NarNode` tree from CAS data (load directories from SQLite, concatenate file chunks from disk)
3. Directories verified against expected blake3 digest on load
4. Serialize back to NAR bytes via `write_nar()`

### Compression options

Two independent compression knobs under `[compression]` in the server config:

- **`compress_chunks`** (default: `true`) — zstd-compresses individual CAS chunks on disk. Existing compressed chunks continue to decompress correctly when this is disabled; only newly written chunks are affected.
  - **When to disable**: high-throughput ingest where CPU is the bottleneck, or when disk space is cheap and you want to minimize write amplification and memory pressure from per-chunk zstd encoder contexts.

- **`compress_nars`** (default: `false`) — zstd-compresses reconstructed NAR files before serving. When enabled, narinfo advertises `Compression: zstd` and URLs use `.nar.zst`.
  - **When to disable** (keep default): clients and server are on the same LAN or localhost, where bandwidth is plentiful and compression just adds CPU overhead. Also unnecessary when the HTTP compression middleware (`[compression] enable = true`) already handles transport-level zstd, since clients that accept `Accept-Encoding: zstd` get compressed responses either way.
  - **When to enable**: serving clients over WAN or metered connections where narinfo-level compression lets Nix's own `builtins.fetchurl` decompress the NAR directly, without relying on HTTP middleware. Also useful when clients do not send `Accept-Encoding: zstd` (e.g. stock Nix without the ekapkgs client).

### Chunk-level negotiation (`NegotiateChunks` RPC)

Server-side (`api/negotiate.rs`): walks requested paths' Merkle trees and returns root nodes, directory data, file-chunk mappings, and only the chunks the client is missing. Request size capped (10K want, 10K have, 500K have_chunks).

Client-side (`cas_pull.rs`, `chunk_store.rs`): maintains a local chunk store at `~/.cache/ekapkgs/castore/` with SQLite metadata, trimmed (LRU by path, chunks freed when no kept path reaches them) to 8 GiB once it passes 10 GiB. Downloads missing chunks in parallel with blake3 verification, reassembles NARs, verifies sha256 against narinfo hash, then imports to nix store. Falls back to NAR streaming on failure.

### 3-tier pull fallback

Every client download (`cache pull`/`warm`, `build`, `run`, prefetch before `system`/`home`/`develop`/`deploy`, and fuse) goes through `prefetch.rs` (`prefetch_paths`, `pull_closure`), which tries in order:
1. **CAS chunks** — if server has CAS data, negotiate at chunk level
2. **gRPC streaming** — stream full NARs over `StreamNars` RPC
3. **HTTP batch** — individual HTTP GET per NAR

Each tier passes the paths it could not import to the next, on failure or if the server doesn't support it.

### Startup integrity and crash recovery

Startup never scans the database, so systemd's start timeout can't be hit on a large cache. Startup checks use `EXISTS` instead of `COUNT(*)`; the only slow steps left are SQLite reading a large WAL on open and building a missing GC index, and both are logged with their size or duration.

- `_meta.clean_shutdown` is set to `0` at startup and `1` in `on_shutdown` (via `CastoreBackend::shutdown`). The server handles SIGTERM/SIGINT by draining connections (10s cap) and then calling `on_shutdown`.
- If the previous run was unclean, `spawn_integrity_check` runs `PRAGMA quick_check` on a read-only connection in the background while the server keeps serving. `mark_clean_shutdown` is skipped until that check passes, so an interrupted check runs again on the next start.
- If corruption is found, it writes `castore.db.needs-recovery` and exits with status 75. On restart, `open_db` sees the marker, renames the DB to `castore.db.corrupt-<ts>`, starts with an empty DB, and `spawn_recovery` copies back whatever rows it can read.
- The copy source is recorded in `castore.db.recover-from`. If the server restarts before the copy finishes, it resumes on the next start (inserts are `OR IGNORE`, and packed chunks are checked before appending). The marker is removed when the copy completes.
- While recovery runs: the GC-only indexes (`GC_INDEXES`) are dropped and rebuilt at the end, the writer uses a 512 MiB cache and `synchronous=NORMAL`, the bloom filters stay bypassed so recovered rows are served immediately, and `path_files_ready` stays `false` so GC and the `path_files` backfill don't run.

### Startup logging

Each step of `CastoreBackend::new`/`open_db` logs at info level: database and WAL size, open time, schema version, missing GC indexes being built, clean-shutdown state, pack count, and a summary of which background tasks will run. Background tasks (warmup, integrity check, backfill, recovery) log when they start and finish. Backfill and recovery also log progress every 30 s (`PROGRESS_INTERVAL`, `TableProgress`).

### Uploads (`PUT /nar`, `api/upload.rs`)

- At most `PUSH_PERMITS` (4) NARs ingest at once. An upload that has to wait is counted in `UploadQueue` and its body is spooled to an anonymous file in `{root}/spool` until it gets a slot. The ingest then reads the spool, then the rest of the body.
- Why spool: if the server stops reading, the client's TCP window closes. Clients that set `TCP_USER_TIMEOUT` (reqwest defaults to 30s on Linux) then have their kernel drop the connection with ETIMEDOUT. That broke `ekapkgs cache push` from post-build hooks whenever uploads queued behind a long ingest.
- `server.upload_spool_max_size` (default `"16GiB"`, `"0"` disables) caps spooled bytes across all queued uploads. Past the cap, uploads wait unread again, and a warning says so.
- `server.upload_request_timeout_secs` (3600) covers every PUT, narinfos included. A narinfo write isn't cancelled by the timeout, so the 30s general budget used to answer 408 for writes that then succeeded.
- Diagnostics: a failed upload logs one warning with the peer address, the bytes received vs Content-Length, the queue wait, how long the body sat unread, and whether it failed while queued or how far into its ingest. Narinfo writes over 10s log where the time went, and every 408 is logged with its budget. Metrics: `ekapkgs_push_nar_failures_total{reason}`, `ekapkgs_push_queue_wait_seconds`, `ekapkgs_push_uploads_queued`. The HTTP metrics layer wraps the timeout, so 408s show up in `ekapkgs_http_requests_total`. `ekapkgs cache status` shows queued uploads and spool usage.
- Client (`commands/cache/push.rs`): the push client sets `TCP_USER_TIMEOUT` to 600s, retries a NAR upload up to 3 times on connection errors and 408/429/502/503/504, and reports the HTTP error rather than the broken pipe `nix-store --dump` dies of when an upload is cut off.

### Memory introspection

`CacheStatus` returns `MemoryStats`, and `ekapkgs cache status` prints it. It has process totals from `/proc/self/status` (RSS, anonymous, file-backed, peak) and one `MemoryComponent` per large structure (`CastoreBackend::memory_components` plus the narinfo/delta caches and in-flight semaphore counts in `api/negotiate.rs`). Locks are only `try_lock`ed, so a busy structure shows as busy instead of blocking the RPC.

`unsafe_code` is forbidden, so SQLite's own allocator stats (`sqlite3_db_status`) aren't available. SQLite page caches are reported as their `PRAGMA cache_size` limits (`is_limit`): 64 MiB for the writer (512 MiB during recovery) and 16 MiB for each reader connection that is open. The mmapped database's resident pages come from `/proc/self/smaps`; each connection maps the file separately, so they are summed as `Pss`, which counts a page once however many connections map it (the plain `Rss` sum is shown in the detail).

`MemoryStats.allocator` carries jemalloc's stats (`tikv_jemalloc_ctl::stats`): live bytes, active pages, metadata, and resident (an upper bound). jemalloc replaces `malloc` for the whole process, so these include SQLite's and zstd's allocations.

### Allocator and threads

`ekapkgs-serve` uses jemalloc (`tikv-jemallocator`, unprefixed so C code uses it too) with background purge threads enabled at startup. glibc malloc kept freed upload buffers resident indefinitely (3 GiB after a 7.8 GB upload test, 14 GiB in production); without background threads jemalloc only purges when something allocates, so an idle server would keep its peak.

The tokio runtime uses at most 16 worker threads (`MAX_WORKER_THREADS`; `TOKIO_WORKER_THREADS` overrides). Heavy work runs on the blocking pool.

### Reader pool

`acquire_reader` takes the first free connection in pool order, so light load reuses a few connections. `spawn_wal_maintenance` closes readers unused for 5 minutes (`close_unused_readers`), freeing their page caches and mmaps. Reader caches are 16 MiB: each reader caches pages separately, and the kernel page cache already holds one shared, reclaimable copy.

### Memory bounds

- Uploads: `PUSH_PERMITS` (4) streamed ingests
- NAR serves: `NAR_PERMITS` (8) streams; Range requests on uncompressed NARs stream from the requested offset (`get_nar_range`), others are buffered
- Deltas: `DELTA_PERMITS` (4) across all negotiate requests, each up to two 64 MiB NARs
- `NegotiateChunks`: `CHUNK_NEGOTIATE_PERMITS` (8) concurrent requests
- LDM zstd encoders for HTTP NAR responses: `max_ldm_encoders` (default 4, about 40 MiB each); responses without a permit are compressed without LDM

### GC support

- `evict_path()` walks the Merkle tree, deletes the path, removes orphaned file_chunks and chunks (computed reference checks, not tracked ref_count)
- `update_access()` for batch last-access updates
- `paths_by_access_asc()` for LRU eviction ordering
- Shared chunks (referenced by multiple paths) are preserved until all referencing paths are evicted
- The castore GC compares `max_size` against `SUM(chunks.size)`, i.e. deduplicated chunk bytes *before* compression, not disk usage. The filesystem GC uses NAR + narinfo file sizes.
- The filesystem GC registers paths from a directory scan at startup; paths pushed later are registered by `flush_accesses` when their access update matches no row (it reads `{hash}.narinfo` and calls `register_path`).
- `evict_path()` unlinks chunk files only after its transaction commits.

### GC status (`CacheStatus.gc`, `ekapkgs cache status`)

`GcTracker` (`gc.rs`) holds the parsed `GcConfig` and a `GcState` that both GC loops update after every check via `record_outcome`: size at the last check, the last run that evicted something (time, duration, paths, bytes, size before/after), why the last check stopped short of the target (`blocked_reason`: backfill/recovery deferral, all paths pinned, or not enough evictable paths) and the last error. `api/negotiate.rs::gc_status` turns it into `GcStatus`; it is `enabled = false` when no `[storage.gc]` is configured.

Eviction over the last 24h and 7d comes from the hourly `cache_history.db` snapshots (`history::freed_in_window`), so it survives restarts. The GC counters restart at zero with the server; a decrease between snapshots is treated as a restart. `*_covered_secs` says how much of each window the history spans. The client derives a per-day rate and a full-turnover estimate (current size / daily eviction) from the 7d window.

`CacheStatus` also reports `pack_bytes` and `pack_dead_bytes` (pack file sizes minus the bytes live chunk rows point at, from `compute_stats`, cached 5 minutes like the other stats). Dead bytes are what GC evicted from packs but can't reclaim until packs are compacted. Records of an upload that hasn't committed yet count as dead, so it's approximate.

### HTTP endpoints

- `GET/PUT /cas/chunk/{b3hex}` — individual chunk download/upload with blake3 verification
- `GET /nar/{hash}.nar` — transparently reconstructs NAR from CAS chunks

### Protobuf types (`proto/ekapkgs/v1/castore.proto`)

- `CaNode` — oneof: `CaDirectoryNode`, `CaFileNode`, `CaSymlinkNode`
- `CaDirectory` — repeated `CaDirectoryEntry` (name + CaNode)
- `B3Digest` — 32-byte blake3 digest
- `ChunkMeta` — digest + size
- `ChunkNegotiateRequest/Response` — chunk-level negotiation messages
- `CaPathMapping` — store path hash → root CaNode
- `FileChunkMapping` — file digest → ordered chunk list
