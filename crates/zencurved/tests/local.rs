//! The local socket of `zencurved --simulate`: the machine's own console controls the
//! daemon without pairing or signatures, the LAN still cannot, and the socket is the
//! owner's alone.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Set in the re-executed copy of this test binary that connects as another user.
const PEER_ENV: &str = "ZC_LOCAL_PEER_SOCKET";

struct Daemon {
    child: Child,
    port: u16,
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &Path) -> Daemon {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_zencurved"))
        .arg("--simulate")
        .arg(dir)
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .env("RUST_LOG", "warn")
        .env_remove("NOTIFY_SOCKET")
        .env_remove("WATCHDOG_USEC")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let d = Daemon {
        child,
        port,
        socket: dir.join("run").join("local.sock"),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while local(&d.socket, "GET", "/api/status", "").map(|r| r.0) != Some(200) {
        assert!(Instant::now() < deadline, "the local socket never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    d
}

/// Status and body of one request over `stream`; `None` without an answer.
fn exchange(
    mut stream: impl Read + Write,
    method: &str,
    path: &str,
    body: &str,
) -> Option<(u16, String)> {
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp).ok()?;
    let status = resp.split_whitespace().nth(1)?.parse().ok()?;
    let body = resp
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    Some((status, body))
}

fn local(socket: &Path, method: &str, path: &str, body: &str) -> Option<(u16, String)> {
    let s = UnixStream::connect(socket).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    exchange(s, method, path, body)
}

fn tcp(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    // A LAN client names the machine by its address.
    let mut s = s;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let status = resp.split_whitespace().nth(1).unwrap().parse().unwrap();
    (
        status,
        resp.split_once("\r\n\r\n")
            .map_or("", |(_, b)| b)
            .to_owned(),
    )
}

#[test]
fn the_console_controls_without_signatures_and_the_lan_still_needs_them() {
    let t = tempfile::tempdir().unwrap();
    let d = start(t.path());
    let mode = std::fs::metadata(&d.socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let (status, body) = tcp(d.port, "POST", "/api/session/start", "{}");
    assert_eq!(status, 401, "{body}");
    assert!(body.contains("unpaired"), "{body}");
    // The pairing code is the console's: never on the LAN.
    assert_eq!(tcp(d.port, "GET", "/api/console", "").0, 404);

    let (status, body) = local(&d.socket, "POST", "/api/session/start", "{}").unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("session_id"), "{body}");
    let (status, body) = local(&d.socket, "POST", "/api/session/stop", "{}").unwrap();
    assert_eq!(status, 200, "{body}");
    let (status, body) = local(&d.socket, "GET", "/api/status", "").unwrap();
    assert_eq!(status, 200);
    assert!(body.contains("\"status\":\"stopped\""), "{body}");

    let (status, body) = local(&d.socket, "GET", "/api/console", "").unwrap();
    assert_eq!(status, 200, "{body}");
    let p: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(p["code"].as_str().unwrap().len(), 24, "{p}");
    // The console has no key to wrap an add-device code with.
    let (status, body) = local(
        &d.socket,
        "POST",
        "/api/devices/pairing",
        r#"{"wrapped":"e230566ad246134039e579b97b7d3e3040fca9c4"}"#,
    )
    .unwrap();
    assert_eq!(status, 409, "{body}");
}

/// The re-executed half of the next test: connects as the user it was started as and
/// prints how many bytes of an answer it got.
#[test]
fn peer_helper() {
    let Ok(socket) = std::env::var(PEER_ENV) else {
        return;
    };
    let got = UnixStream::connect(&socket)
        .inspect_err(|e| println!("PEER CONNECT {e}"))
        .ok()
        .and_then(|s| {
            println!("PEER CONNECTED");
            s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
            let mut s = s;
            s.write_all(
                b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .ok()?;
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            Some(buf.len())
        })
        .unwrap_or(0);
    println!("PEER GOT {got}");
}

/// Even with the file mode opened up, a client of another user is closed unanswered.
#[test]
fn the_socket_refuses_other_users() {
    if rustix::process::geteuid().as_raw() != 0 {
        eprintln!("skipped: needs root to connect as another user");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let d = start(t.path());
    // Reachable for `nobody`: the path, the socket and a copy of this test binary.
    for p in [t.path(), &t.path().join("run")] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::set_permissions(&d.socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let exe = t.path().join("peer");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(&exe)
        .args(["--exact", "peer_helper", "--nocapture", "--test-threads=1"])
        .env(PEER_ENV, &d.socket)
        .uid(65534)
        .gid(65534)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("PEER CONNECTED") && stdout.contains("PEER GOT 0"),
        "{stdout}"
    );
    // The owner still gets answers.
    assert_eq!(local(&d.socket, "GET", "/api/status", "").unwrap().0, 200);
}
