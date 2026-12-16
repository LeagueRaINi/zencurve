//! The local socket: `<run dir>/local.sock` (`/run/zencurve/local.sock` on the image), the
//! same HTTP API as the TCP listener for the machine's own console (`zencurve-console` on
//! tty1). Mode 0600, and only peers with the daemon's own user id (root on the image) or
//! root are served. A request on it is the owner at the machine: every signed endpoint
//! accepts it without pairing or signature (DESIGN.md, HTTP API: physical access to the
//! console already means a root shell on tty2). `GET /api/console` (the pairing code and
//! the paired devices) exists only here.

use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;

use crate::shared::Shared;

pub const SOCKET: &str = "local.sock";
/// Connections served at once (the console holds one or two).
const MAX_CONNECTIONS: usize = 16;
/// A client must send each request's headers within this, idle keep-alive included.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// Set on every request that came in over the local socket.
#[derive(Debug, Clone, Copy)]
pub struct Local;

pub fn path(run_dir: &Path) -> PathBuf {
    run_dir.join(SOCKET)
}

/// Whether a peer with user id `peer` may use the socket of a daemon running as `own`.
pub fn allowed(peer: u32, own: u32) -> bool {
    peer == own || peer == 0
}

/// Binds `path` with mode 0600: bound under a temporary name, restricted, then renamed
/// over whatever an earlier daemon left there, so it is never reachable with a wider mode.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(&tmp)?;
    let placed = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// The TCP router plus `GET /api/console`.
pub fn router(shared: Arc<Shared>) -> Router {
    crate::http::router(Arc::clone(&shared)).route("/api/console", get(console).with_state(shared))
}

async fn console(State(shared): State<Arc<Shared>>) -> Response {
    Json(crate::console::pairing(&shared)).into_response()
}

/// `serve` for as long as the daemon runs. Without the socket (`bind` failed, logged) or
/// after it failed, the daemon goes on serving the LAN: only the console cannot reach it.
pub async fn run(listener: Option<UnixListener>, app: Router) {
    if let Some(listener) = listener
        && let Err(e) = serve(listener, app).await
    {
        tracing::error!("local socket: {e}");
    }
    std::future::pending::<()>().await;
}

/// Serves `app` on `listener` (from `bind`; call within the runtime): at most
/// `MAX_CONNECTIONS` at a time, peers that `allowed` refuses are closed at once.
async fn serve(listener: UnixListener, app: Router) -> io::Result<()> {
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let own = rustix::process::geteuid().as_raw();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&slots).acquire_owned().await else {
            return Ok(());
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!("local socket accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        match stream.peer_cred() {
            Ok(cred) if allowed(cred.uid(), own) => {}
            Ok(cred) => {
                tracing::warn!("local socket: refused a client with user id {}", cred.uid());
                continue;
            }
            Err(e) => {
                tracing::warn!("local socket: the client's credentials: {e}");
                continue;
            }
        }
        let app = app.clone();
        let service =
            hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(Local);
                let mut app = app.clone();
                async move { tower_service::Service::call(&mut app, req.map(Body::new)).await }
            });
        tokio::spawn(async move {
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT);
            let conn = builder.serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            if let Err(e) = conn.await {
                tracing::debug!("local connection: {e}");
            }
            drop(permit);
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::os::unix::fs::FileTypeExt as _;

    use super::*;

    #[test]
    fn only_the_daemons_own_user_and_root_are_served() {
        assert!(allowed(0, 0));
        assert!(!allowed(1000, 0), "a user may not act as the console");
        assert!(allowed(1000, 1000), "--simulate as a user: that user");
        assert!(allowed(0, 1000));
        assert!(!allowed(1001, 1000));
    }

    #[test]
    fn the_socket_is_mode_0600_and_replaces_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(&dir.path().join("run"));
        let first = bind(&path).unwrap();
        drop(first);
        // A daemon that died left its socket behind: the next one binds over it.
        let listener = bind(&path).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from(SOCKET)],
            "no temporary left"
        );
        std::os::unix::net::UnixStream::connect(&path).unwrap();
        drop(listener);
    }
}
