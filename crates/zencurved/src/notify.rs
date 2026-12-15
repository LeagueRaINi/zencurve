//! systemd `Type=notify` protocol (no libsystemd): `READY=1`, `STOPPING=1`, and the
//! service watchdog (I6), petted only while the orchestrator is demonstrably alive.

use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::shared::Shared;

type NotifySocket = std::io::Result<Option<(UnixDatagram, SocketAddr)>>;

/// The socket to `$NOTIFY_SOCKET` (path or `@abstract`), opened once: petting must not need
/// a free file descriptor. `None` when not under systemd.
static SOCKET: LazyLock<NotifySocket> = LazyLock::new(|| {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(None);
    };
    let bytes = path.as_bytes();
    let addr = match bytes.strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(&path)?,
    };
    Ok(Some((UnixDatagram::unbound()?, addr)))
});

/// Sends `msg` to systemd. Not under systemd: no-op.
pub fn notify(msg: &str) -> std::io::Result<()> {
    match &*SOCKET {
        Ok(Some((sock, addr))) => sock.send_to_addr(msg.as_bytes(), addr).map(|_| ()),
        Ok(None) => Ok(()),
        Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
    }
}

/// The fan control thread ticks every second; this long without one is a hung thread.
const FANS_STALL: Duration = Duration::from_secs(15);

/// The petting interval: half of `WATCHDOG_USEC`, when the watchdog is meant for this
/// process (`WATCHDOG_PID` absent or equal to `own_pid`).
pub fn watchdog_interval(usec: Option<&str>, pid: Option<&str>, own_pid: u32) -> Option<Duration> {
    if let Some(pid) = pid
        && pid.trim().parse::<u32>().ok() != Some(own_pid)
    {
        return None;
    }
    let usec: u64 = usec?.trim().parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec / 2))
}

/// Pets the systemd watchdog every `interval` while the orchestrator is alive: it bumped
/// its progress tick within a full watchdog period, or a test it started is still inside
/// its deadline. Otherwise it stops petting and systemd restarts the daemon. Without an
/// orchestrator (state `error`, serving only) the process being up is all there is.
///
/// The fan control thread must have ticked within `FANS_STALL` in every mode.
pub fn spawn_watchdog(shared: Arc<Shared>, orchestrated: bool) {
    let interval = watchdog_interval(
        std::env::var("WATCHDOG_USEC").ok().as_deref(),
        std::env::var("WATCHDOG_PID").ok().as_deref(),
        std::process::id(),
    );
    let Some(interval) = interval else {
        return;
    };
    let stall = interval * 2;
    let spawned = std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            loop {
                if !shared.fans_fresh(FANS_STALL) {
                    tracing::error!("fan control stalled: no longer petting the watchdog");
                } else if orchestrated && !shared.orchestrator_alive(stall) {
                    tracing::error!("orchestrator stalled: no longer petting the watchdog");
                } else if let Err(e) = notify("WATCHDOG=1") {
                    tracing::warn!("sd_notify WATCHDOG=1: {e}");
                }
                std::thread::sleep(interval);
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the watchdog thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_interval_is_half_the_period_and_only_for_us() {
        assert_eq!(
            watchdog_interval(Some("60000000"), None, 7),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            watchdog_interval(Some("60000000"), Some("7"), 7),
            Some(Duration::from_secs(30))
        );
        assert_eq!(watchdog_interval(Some("60000000"), Some("8"), 7), None);
        assert_eq!(watchdog_interval(Some("0"), None, 7), None);
        assert_eq!(watchdog_interval(Some("garbage"), None, 7), None);
        assert_eq!(watchdog_interval(None, None, 7), None);
    }
}
