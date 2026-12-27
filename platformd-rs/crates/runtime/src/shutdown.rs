// The kernel applies no default signal disposition to PID 1 of a pid
// namespace: an unhandled SIGTERM is dropped, not fatal. A native grain
// launched directly by crun is that PID 1, so without a handler every
// graceful stop (hibernation, user stop, backup quiesce) waits out the
// supervisor's grace period and ends in SIGKILL.

use tokio::signal::unix::{signal, SignalKind};

/// Exit 0 on SIGTERM if this process is PID 1; otherwise do nothing.
/// Helpers running under a grain's own init (the egress bridge, a
/// start.sh) keep the default disposition, which already terminates them.
///
/// The exit happens on a runtime task, so on the current-thread runtime
/// grains use it never lands in the middle of a synchronous state write.
pub(crate) fn exit_on_sigterm_as_pid1() {
    if std::process::id() != 1 {
        return;
    }
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::spawn(async move {
                if term.recv().await.is_some() {
                    tracing::info!("SIGTERM: exiting");
                    std::process::exit(0);
                }
            });
        }
        Err(e) => tracing::warn!("SIGTERM handler not installed: {e}"),
    }
}
