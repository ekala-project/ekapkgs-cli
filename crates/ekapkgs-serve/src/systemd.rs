//! systemd integration (readiness, watchdog, socket activation) and graceful
//! shutdown.

/// How long in-flight requests get to finish after a shutdown signal before
/// the server stops anyway. Kept well under systemd's stop timeout so the
/// clean-shutdown marker is always written.
pub(crate) const SHUTDOWN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolve on SIGTERM or SIGINT.
pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            },
            Err(e) => {
                tracing::warn!("failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            },
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received — draining connections");
    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Stopping]);
}

/// Resolve once the shutdown channel flips to `true`.
pub(crate) async fn wait_for_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Drive `serve` to completion, but once shutdown is requested give it at most
/// `SHUTDOWN_DRAIN_TIMEOUT` to drain (long-lived streams would otherwise hold
/// shutdown open until systemd sends SIGKILL).
pub(crate) async fn serve_with_drain_deadline<F>(
    serve: F,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()>
where
    F: std::future::IntoFuture<Output = std::io::Result<()>>,
{
    let serve = serve.into_future();
    tokio::pin!(serve);
    tokio::select! {
        res = &mut serve => return res,
        () = wait_for_shutdown(shutdown_rx) => {},
    }
    if let Ok(res) = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, serve).await {
        res
    } else {
        tracing::warn!(
            "connections still open after {SHUTDOWN_DRAIN_TIMEOUT:?} — shutting down anyway"
        );
        Ok(())
    }
}

/// Send `READY=1` to systemd if the notify socket is available.
pub(crate) fn notify_ready() {
    STARTUP_DONE.store(true, std::sync::atomic::Ordering::Release);
    if let Err(e) = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]) {
        tracing::warn!("sd_notify READY=1 failed (non-fatal): {e}");
    }
}

/// Set once READY=1 has been sent; stops the startup timeout extender.
static STARTUP_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How often the startup extender pings systemd, and how much time each ping
/// asks for. Each ping grants more than the interval, so the deadline never
/// lapses between pings.
const STARTUP_EXTEND_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const STARTUP_EXTEND_BY: std::time::Duration = std::time::Duration::from_secs(30);

/// Keep systemd from killing the service while startup is still working.
///
/// Opening a large database (rebuilding the WAL index, checkpointing a WAL
/// left by a crash) can take longer than `TimeoutStartSec`. Being killed
/// mid-start leaves the database unclean, so the next start does even more
/// work. While startup runs, this sends EXTEND_TIMEOUT_USEC so systemd keeps
/// waiting as long as the process is alive and making progress.
pub(crate) fn spawn_startup_timeout_extender() {
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        return;
    }
    let usec = u32::try_from(STARTUP_EXTEND_BY.as_micros()).unwrap_or(u32::MAX);
    std::thread::Builder::new()
        .name("sd-startup".into())
        .spawn(move || {
            while !STARTUP_DONE.load(std::sync::atomic::Ordering::Acquire) {
                let _ =
                    sd_notify::notify(false, &[sd_notify::NotifyState::ExtendTimeoutUsec(usec)]);
                std::thread::sleep(STARTUP_EXTEND_INTERVAL);
            }
        })
        .expect("failed to spawn startup timeout extender");
}

/// Spawn a watchdog thread that pings systemd at half the configured interval.
///
/// This runs on a dedicated OS thread rather than a tokio task so that watchdog
/// pings are not blocked when the async runtime is saturated with request handling.
pub(crate) fn spawn_watchdog() {
    let Some(watchdog_usec) = std::env::var("WATCHDOG_USEC")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };

    let interval =
        std::time::Duration::from_micros(watchdog_usec / 2).max(std::time::Duration::from_secs(1));

    std::thread::Builder::new()
        .name("sd-watchdog".into())
        .spawn(move || {
            loop {
                std::thread::sleep(interval);
                let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Watchdog]);
            }
        })
        .expect("failed to spawn watchdog thread");
}

/// Attempt systemd socket activation via inherited file descriptors.
///
/// Uses the `listenfd` crate which handles LISTEN_PID checking, FD_CLOEXEC,
/// and non-blocking mode safely.
pub(crate) fn try_socket_activation() -> color_eyre::Result<Option<tokio::net::TcpListener>> {
    let mut listenfd = listenfd::ListenFd::from_env();

    match listenfd.take_tcp_listener(0) {
        Ok(Some(std_listener)) => {
            std_listener.set_nonblocking(true)?;
            let listener = tokio::net::TcpListener::from_std(std_listener)?;
            Ok(Some(listener))
        },
        Ok(None) | Err(_) => Ok(None),
    }
}
