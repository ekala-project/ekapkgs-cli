use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ekapkgs_ui::format::format_bytes;

use crate::AppState;

/// Validate that a string looks like a nix store hash: only lowercase alphanumeric.
fn is_valid_nix_hash(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Validate that a narinfo URL field is safe: `nar/{hash}.nar[.{ext}]`.
/// Rejects path traversal and unexpected URL patterns.
fn is_valid_nar_url(s: &str) -> bool {
    // Must start with "nar/" and the remainder must be a valid NAR filename.
    match s.strip_prefix("nar/") {
        Some(filename) => is_valid_nar_filename(filename),
        None => false,
    }
}

/// Validate that a NAR filename is safe: `{hash}.nar` or `{hash}.nar.{compression}`.
fn is_valid_nar_filename(s: &str) -> bool {
    // Must not contain path separators or traversal.
    if s.contains('/') || s.contains('\\') || s.contains("..") {
        return false;
    }

    // Expected formats: {hash}.nar, {hash}.nar.xz, {hash}.nar.zst
    let hash = if let Some(h) = s.strip_suffix(".nar.xz") {
        h
    } else if let Some(h) = s.strip_suffix(".nar.zst") {
        h
    } else if let Some(h) = s.strip_suffix(".nar") {
        h
    } else {
        return false;
    };

    is_valid_nix_hash(hash)
}

/// Validate the bearer token against the configured write tokens.
#[allow(clippy::result_large_err)]
pub async fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let tokens = state.write_tokens.read().await;
    if tokens.is_empty() {
        return Err((StatusCode::FORBIDDEN, "push not enabled").into_response());
    }

    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    match auth {
        Some(token) if tokens.contains(&token.to_owned()) => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "invalid or missing token").into_response()),
    }
}

/// A narinfo write slower than this is logged with where the time went.
const SLOW_NARINFO_WRITE: Duration = Duration::from_secs(10);

/// PUT /{hash}.narinfo
pub async fn put_narinfo(
    State(state): State<Arc<AppState>>,
    peer: super::Peer,
    headers: HeaderMap,
    Path(hash_narinfo): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(e) = check_auth(&state, &headers).await {
        return e;
    }

    let hash = hash_narinfo
        .strip_suffix(".narinfo")
        .unwrap_or(&hash_narinfo);

    if !is_valid_nix_hash(hash) {
        return (StatusCode::BAD_REQUEST, "invalid hash").into_response();
    }

    let Ok(content) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid utf-8").into_response();
    };

    // Re-sign the narinfo with our key before storing.
    let narinfo = match crate::storage::NarInfo::parse(content) {
        Some(mut ni) => {
            // Verify the narinfo's StorePath hash matches the URL hash.
            match ni.store_path_hash() {
                Some(sp_hash) if sp_hash == hash => {},
                _ => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "narinfo StorePath hash does not match URL",
                    )
                        .into_response();
                },
            }

            // Validate the URL field to prevent path traversal via stored narinfo.
            if !is_valid_nar_url(&ni.url) {
                return (StatusCode::BAD_REQUEST, "invalid narinfo URL field").into_response();
            }

            let fingerprint = crate::signing::NarInfoSigner::fingerprint(
                &ni.store_path,
                &ni.nar_hash,
                ni.nar_size,
                &ni.references,
            );
            state
                .signer
                .apply_signature(&mut ni.signatures, &fingerprint);
            ni
        },
        None => return (StatusCode::BAD_REQUEST, "invalid narinfo").into_response(),
    };

    let signed_content = narinfo.to_narinfo_string();

    // Storing a narinfo takes the castore write lock, which a concurrent NAR
    // ingest can hold for seconds. Bound how many uploads wait on it and keep
    // the wait on the blocking pool so the async workers stay free to accept
    // connections and answer reads.
    let started = Instant::now();
    let Ok(permit) = state.narinfo_write_semaphore.clone().acquire_owned().await else {
        return (StatusCode::SERVICE_UNAVAILABLE, "server shutting down").into_response();
    };
    let slot_wait = started.elapsed();
    let st = Arc::clone(&state);
    let hash_owned = hash.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        st.storage.put_narinfo(&hash_owned, &signed_content)
    })
    .await
    .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    // Past the request timeout the client has already been sent a 408 while
    // the write went on and, most likely, succeeded.
    let total = started.elapsed();
    if total >= SLOW_NARINFO_WRITE {
        tracing::warn!(
            "narinfo {hash} from {peer} took {total:.1?} to store: {slot_wait:.1?} waiting for \
             one of the narinfo write slots, {:.1?} in storage (waiting for the store's write \
             lock, held by NAR commits and GC)",
            total.saturating_sub(slot_wait)
        );
    }

    match result {
        Ok(true) => {
            state.metrics.push_narinfo_total.inc();
            // Register with GC tracker if present.
            if let Some(ref tracker) = state.gc_tracker {
                tracker.record_access(hash);
            }
            tracing::debug!("Stored narinfo for {hash}");
            (StatusCode::OK, "ok").into_response()
        },
        Ok(false) => (StatusCode::METHOD_NOT_ALLOWED, "read-only backend").into_response(),
        Err(e) => {
            tracing::error!("Failed to store narinfo {hash} from {peer}: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        },
    }
}

/// Largest NAR accepted by `PUT /nar/{file}`.
pub const NAR_BODY_LIMIT: usize = 8 * 1024 * 1024 * 1024;

/// Body frames buffered between the HTTP connection and the ingest. Frames
/// are at most a few hundred KiB, so this bounds an upload's buffered data
/// to a few MiB.
const UPLOAD_CHANNEL_FRAMES: usize = 8;

/// Write buffer for spooling a queued upload to disk.
const SPOOL_BUF: usize = 1024 * 1024;

/// A body left unread this long is called out when its upload fails:
/// clients with a TCP user timeout (reqwest's default is 30s) abort uploads
/// the server stops reading.
const UNREAD_NOTE: Duration = Duration::from_secs(1);

/// NAR uploads waiting for an ingest slot (`AppState::push_semaphore`), and
/// the disk space their spooled bodies use.
///
/// A queued upload's body is read into an anonymous file rather than left on
/// the socket. To a client, a server that stops reading looks like a dead
/// peer: with a TCP user timeout set (reqwest sets 30s by default) its kernel
/// drops the connection, and the upload fails with "connection timed out".
pub struct UploadQueue {
    /// Directory for spool files. They are anonymous (`O_TMPFILE` where
    /// supported, otherwise unlinked on creation), so a crash leaves nothing
    /// behind.
    spool_dir: PathBuf,
    /// Most bytes all queued uploads may spool at once. 0 disables spooling.
    spool_limit: u64,
    spooled: AtomicU64,
    queued: AtomicUsize,
}

impl UploadQueue {
    pub fn new(spool_dir: PathBuf, spool_limit: u64) -> Self {
        Self {
            spool_dir,
            spool_limit,
            spooled: AtomicU64::new(0),
            queued: AtomicUsize::new(0),
        }
    }

    /// Uploads waiting for an ingest slot.
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    /// Bytes of queued uploads currently spooled to disk.
    pub fn spooled_bytes(&self) -> u64 {
        self.spooled.load(Ordering::Relaxed)
    }

    pub fn spool_limit(&self) -> u64 {
        self.spool_limit
    }

    fn has_room(&self) -> bool {
        self.spooled_bytes() < self.spool_limit
    }
}

/// Counts an upload as queued while it lives.
struct QueuedGuard<'a>(&'a AppState);

impl<'a> QueuedGuard<'a> {
    fn new(state: &'a AppState) -> Self {
        state.upload_queue.queued.fetch_add(1, Ordering::Relaxed);
        state.metrics.push_uploads_queued.inc();
        Self(state)
    }
}

impl Drop for QueuedGuard<'_> {
    fn drop(&mut self) {
        self.0.upload_queue.queued.fetch_sub(1, Ordering::Relaxed);
        self.0.metrics.push_uploads_queued.dec();
    }
}

/// Spooled bytes counted against `UploadQueue::spool_limit`, released when
/// the spool file is dropped (which also frees its disk space).
struct SpoolReservation {
    queue: Arc<UploadQueue>,
    bytes: u64,
}

impl Drop for SpoolReservation {
    fn drop(&mut self) {
        self.queue.spooled.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// The part of a queued upload's body read while it waits for a slot.
struct SpoolWriter {
    out: tokio::io::BufWriter<tokio::fs::File>,
    reservation: SpoolReservation,
}

impl SpoolWriter {
    async fn create(queue: &Arc<UploadQueue>) -> std::io::Result<Self> {
        let dir = queue.spool_dir.clone();
        let file = tokio::task::spawn_blocking(move || tempfile::tempfile_in(dir))
            .await
            .map_err(std::io::Error::other)??;
        Ok(Self {
            out: tokio::io::BufWriter::with_capacity(SPOOL_BUF, tokio::fs::File::from_std(file)),
            reservation: SpoolReservation {
                queue: Arc::clone(queue),
                bytes: 0,
            },
        })
    }

    async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        let n = data.len() as u64;
        self.reservation
            .queue
            .spooled
            .fetch_add(n, Ordering::Relaxed);
        self.reservation.bytes += n;
        self.out.write_all(data).await
    }

    async fn finish(mut self) -> std::io::Result<Spool> {
        use tokio::io::AsyncWriteExt;

        self.out.flush().await?;
        let file = self.out.into_inner().into_std().await;
        Ok(Spool {
            file,
            _reservation: self.reservation,
        })
    }
}

/// A finished spool file. The ingest reads it before the rest of the body.
struct Spool {
    file: std::fs::File,
    _reservation: SpoolReservation,
}

impl Spool {
    fn rewind(&mut self) -> std::io::Result<()> {
        use std::io::Seek;
        self.file.rewind()
    }
}

impl std::io::Read for Spool {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

/// Why a NAR upload failed.
enum UploadFailure {
    ShuttingDown,
    ReadOnly,
    TooLarge,
    /// The body couldn't be read: the client disconnected, reset or timed out
    /// the connection, or sent less than its Content-Length.
    Read(String),
    /// A queued upload's body couldn't be written to the spool.
    Spool(std::io::Error),
    Ingest(color_eyre::Report),
}

impl UploadFailure {
    /// Label for `push_nar_failures_total`, if counted.
    fn metric_reason(&self) -> Option<&'static str> {
        match self {
            Self::ShuttingDown | Self::ReadOnly => None,
            Self::TooLarge => Some("too_large"),
            Self::Read(_) => Some("client_aborted"),
            Self::Spool(_) => Some("spool_error"),
            Self::Ingest(_) => Some("ingest_error"),
        }
    }

    fn into_response(self) -> Response {
        match self {
            Self::ShuttingDown => {
                (StatusCode::SERVICE_UNAVAILABLE, "server shutting down").into_response()
            },
            Self::ReadOnly => (StatusCode::METHOD_NOT_ALLOWED, "read-only backend").into_response(),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "NAR too large").into_response(),
            Self::Read(_) => {
                (StatusCode::BAD_REQUEST, "failed to read request body").into_response()
            },
            Self::Spool(_) | Self::Ingest(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
            },
        }
    }
}

/// What an upload got through, for the log line when it fails.
#[derive(Default)]
struct UploadProgress {
    /// Body bytes read (spooled or ingested).
    received: u64,
    /// It had to wait for an ingest slot.
    queued: bool,
    /// When it got an ingest slot.
    ingest_started: Option<Instant>,
    /// Time spent waiting for an ingest slot.
    waited: Duration,
    /// Part of `waited` with the body left unread, because spooling was off
    /// or the spool was full.
    unread: Duration,
}

/// Count `data` against the body limit.
fn count_body_bytes(received: &mut u64, data: &[u8]) -> Result<(), UploadFailure> {
    *received += data.len() as u64;
    if *received > NAR_BODY_LIMIT as u64 {
        return Err(UploadFailure::TooLarge);
    }
    Ok(())
}

/// Forward the body's data frames to `tx` until it ends, the ingest stops
/// reading (receiver dropped), or it exceeds `NAR_BODY_LIMIT`. Errors are
/// also sent down the channel so the ingest stops.
async fn pump_body(
    mut body: axum::body::Body,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    received: &mut u64,
) -> Result<(), UploadFailure> {
    use http_body_util::BodyExt;

    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(e) => {
                let msg = super::error_chain(&e);
                let _ = tx.send(Err(std::io::Error::other(msg.clone()))).await;
                return Err(UploadFailure::Read(msg));
            },
        };
        let Ok(data) = frame.into_data() else {
            continue; // trailers
        };
        if let Err(e) = count_body_bytes(received, &data) {
            let _ = tx
                .send(Err(std::io::Error::other("NAR exceeds the size limit")))
                .await;
            return Err(e);
        }
        if tx.send(Ok(data)).await.is_err() {
            // The ingest stopped early (e.g. invalid NAR); its error is
            // reported instead.
            break;
        }
    }
    Ok(())
}

/// Blocking `Read` over body frames sent by `pump_body`.
struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
    current: Bytes,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
        }
    }
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(data)) => self.current = data,
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        bytes::Buf::advance(&mut self.current, n);
        Ok(n)
    }
}

/// An ingest slot, and whatever part of the body was read while waiting
/// for it.
struct IngestSlot {
    permit: tokio::sync::OwnedSemaphorePermit,
    spool: Option<Spool>,
    /// The whole body was read into `spool` while queued.
    body_done: bool,
}

/// Wait for an ingest slot. Meanwhile, read the body into a spool file so
/// the client's connection keeps moving, until the spool limit is reached.
async fn acquire_ingest_slot(
    state: &AppState,
    file: &str,
    body: &mut axum::body::Body,
    progress: &mut UploadProgress,
) -> Result<IngestSlot, UploadFailure> {
    use http_body_util::BodyExt;
    use tokio::sync::TryAcquireError;

    match state.push_semaphore.clone().try_acquire_owned() {
        Ok(permit) => {
            return Ok(IngestSlot {
                permit,
                spool: None,
                body_done: false,
            });
        },
        Err(TryAcquireError::Closed) => return Err(UploadFailure::ShuttingDown),
        Err(TryAcquireError::NoPermits) => {},
    }

    let _queued = QueuedGuard::new(state);
    progress.queued = true;
    let started = Instant::now();
    let queue = &state.upload_queue;
    let mut spooling = queue.spool_limit() > 0;
    let mut unread_since = (!spooling).then(Instant::now);
    let mut spool: Option<SpoolWriter> = None;
    let mut body_done = false;

    let acquire = state.push_semaphore.clone().acquire_owned();
    tokio::pin!(acquire);

    // Record how long the body sat unread when the wait ends, either way.
    let finish_wait = |progress: &mut UploadProgress, unread_since: Option<Instant>| {
        progress.waited = started.elapsed();
        if let Some(since) = unread_since {
            progress.unread += since.elapsed();
        }
    };

    loop {
        tokio::select! {
            biased;
            permit = &mut acquire => {
                finish_wait(progress, unread_since);
                let permit = permit.map_err(|_| UploadFailure::ShuttingDown)?;
                let spool = match spool {
                    Some(w) => Some(w.finish().await.map_err(UploadFailure::Spool)?),
                    None => None,
                };
                return Ok(IngestSlot { permit, spool, body_done });
            },
            frame = body.frame(), if spooling && !body_done => {
                let data = match frame {
                    None => {
                        body_done = true;
                        continue;
                    },
                    Some(Err(e)) => {
                        finish_wait(progress, unread_since);
                        return Err(UploadFailure::Read(super::error_chain(&e)));
                    },
                    Some(Ok(frame)) => match frame.into_data() {
                        Ok(data) => data,
                        Err(_) => continue, // trailers
                    },
                };
                if let Err(e) = count_body_bytes(&mut progress.received, &data) {
                    finish_wait(progress, unread_since);
                    return Err(e);
                }
                let writer = match &mut spool {
                    Some(w) => w,
                    None => spool.insert(
                        SpoolWriter::create(&state.upload_queue)
                            .await
                            .map_err(UploadFailure::Spool)?,
                    ),
                };
                writer.write(&data).await.map_err(UploadFailure::Spool)?;
                if !queue.has_room() {
                    spooling = false;
                    unread_since = Some(Instant::now());
                    tracing::warn!(
                        "upload spool is full ({} of {}); NAR upload {file} waits for an ingest \
                         slot unread after {}. Clients with a TCP user timeout (30s for reqwest) \
                         abort uploads left unread; raise server.upload_spool_max_size",
                        format_bytes(queue.spooled_bytes()),
                        format_bytes(queue.spool_limit()),
                        format_bytes(progress.received),
                    );
                }
            },
        }
    }
}

/// Read the NAR body into the store: wait for an ingest slot (spooling the
/// body meanwhile), then stream the rest of it into the ingest. Returns the
/// NAR's size.
async fn receive_nar(
    state: &Arc<AppState>,
    file: &str,
    mut body: axum::body::Body,
    progress: &mut UploadProgress,
) -> Result<u64, UploadFailure> {
    let IngestSlot {
        permit,
        spool,
        body_done,
    } = acquire_ingest_slot(state, file, &mut body, progress).await?;
    progress.ingest_started = Some(Instant::now());
    state
        .metrics
        .push_queue_wait_seconds
        .observe(progress.waited.as_secs_f64());

    let nar_path = format!("nar/{file}");

    // Stream the body into the ingest instead of collecting it: the ingest
    // chunks and stores files as they arrive, so an upload holds a few
    // frames in memory rather than the whole NAR (twice, once parsed).
    // Ingest runs on the blocking pool: it does file I/O and compression,
    // and on an async worker it would stall that worker for the whole upload.
    let (tx, rx) = tokio::sync::mpsc::channel(UPLOAD_CHANNEL_FRAMES);
    let st = Arc::clone(state);
    let ingest = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let channel = ChannelReader::new(rx);
        match spool {
            Some(mut spool) => {
                spool.rewind()?;
                st.storage
                    .put_nar_from(&nar_path, &mut std::io::Read::chain(spool, channel))
            },
            None => st.storage.put_nar_from(&nar_path, &mut { channel }),
        }
    });
    let pumped = if body_done {
        drop(tx);
        Ok(())
    } else {
        pump_body(body, tx, &mut progress.received).await
    };
    let result = ingest
        .await
        .unwrap_or_else(|e| Err(color_eyre::eyre::eyre!("spawn_blocking join: {e}")));

    // A body error explains an ingest failure better than the ingest's own
    // "unexpected end of NAR".
    pumped?;
    match result {
        Ok(true) => Ok(progress.received),
        Ok(false) => Err(UploadFailure::ReadOnly),
        Err(e) => Err(UploadFailure::Ingest(e)),
    }
}

/// Log a failed upload with enough context to tell who gave up and why.
fn log_upload_failure(
    file: &str,
    peer: super::Peer,
    expected: Option<u64>,
    elapsed: Duration,
    progress: &UploadProgress,
    failure: &UploadFailure,
) {
    let received = match expected {
        Some(n) => format!("{} of {}", format_bytes(progress.received), format_bytes(n)),
        None => format_bytes(progress.received),
    };
    let queued = if progress.queued {
        let mut s = format!("; waited {:.1?} for an ingest slot", progress.waited);
        if progress.unread >= UNREAD_NOTE {
            s.push_str(&format!(
                ", {:.1?} of it with the body unread (spool off or full); clients that set a TCP \
                 user timeout (reqwest: 30s) abort uploads left unread past it",
                progress.unread
            ));
        }
        s
    } else {
        String::new()
    };
    // An upload whose client gave up while queued fails as soon as it gets a
    // slot ("0.0s into its ingest"), when the server first reads it again.
    let stage = match progress.ingest_started {
        Some(t) => format!("{:.1?} into its ingest", t.elapsed()),
        None => "while queued for an ingest slot".to_owned(),
    };

    match failure {
        UploadFailure::ShuttingDown => {
            tracing::info!("NAR upload {file} from {peer} refused: server shutting down");
        },
        UploadFailure::ReadOnly => {},
        UploadFailure::TooLarge => tracing::warn!(
            "NAR upload {file} from {peer} rejected: larger than {}",
            format_bytes(NAR_BODY_LIMIT as u64)
        ),
        UploadFailure::Read(e) => tracing::warn!(
            "NAR upload {file} from {peer} cut off {stage}: {e} (received {received} in \
             {elapsed:.1?}{queued})"
        ),
        UploadFailure::Spool(e) => tracing::error!(
            "NAR upload {file} from {peer} failed: could not spool body while queued: {e} \
             (received {received}{queued})"
        ),
        UploadFailure::Ingest(e) => tracing::error!(
            "Failed to store NAR {file} from {peer}: {e:#} (received {received} in \
             {elapsed:.1?}{queued})"
        ),
    }
}

/// PUT /nar/{file}
pub async fn put_nar(
    State(state): State<Arc<AppState>>,
    peer: super::Peer,
    headers: HeaderMap,
    Path(file): Path<String>,
    body: axum::body::Body,
) -> Response {
    if let Err(e) = check_auth(&state, &headers).await {
        return e;
    }

    if !is_valid_nar_filename(&file) {
        return (StatusCode::BAD_REQUEST, "invalid nar filename").into_response();
    }

    let started = Instant::now();
    let expected = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut progress = UploadProgress::default();

    match receive_nar(&state, &file, body, &mut progress).await {
        Ok(nar_bytes) => {
            state.metrics.push_nar_total.inc();
            state.metrics.push_nar_bytes_total.inc_by(nar_bytes);
            if let Some(ref tracker) = state.gc_tracker {
                let hash = file.split('.').next().unwrap_or(&file);
                tracker.record_access(hash);
            }
            tracing::debug!(
                "Stored NAR {file} ({}) from {peer} in {:.1?}, {:.1?} of it queued",
                format_bytes(nar_bytes),
                started.elapsed(),
                progress.waited
            );
            (StatusCode::OK, "ok").into_response()
        },
        Err(failure) => {
            if let Some(reason) = failure.metric_reason() {
                state
                    .metrics
                    .push_nar_failures_total
                    .with_label_values(&[reason])
                    .inc();
            }
            log_upload_failure(
                &file,
                peer,
                expected,
                started.elapsed(),
                &progress,
                &failure,
            );
            failure.into_response()
        },
    }
}
