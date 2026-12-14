//! `zencurved --simulate` end to end: the real binary, restarted like a rebooted machine
//! whenever zc-sim crashes it, driven over the HTTP API.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::wildcard_enum_match_arm
)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zc_core::{CoControl, CoreId, KernelEvents, UnixMillis};
use zc_sim::{SIM_CRASH_EXIT_CODE, SimConfig, SimMachine};
use zc_tuner::{Command as TunerCommand, Tuner, TunerConfig};

const SEED: u64 = 1;
/// How far above (less aggressive than) its effective limit a final value may land
/// (zc-sim's scenario tolerance).
const TOLERANCE: i32 = 6;

/// The daemon, restarted after every simulated crash (exit 86) like a rebooted machine.
struct Daemon {
    port: u16,
    stop: Arc<AtomicBool>,
    crashes: Arc<AtomicU32>,
    other_exit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn spawn(dir: &Path, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_zencurved"))
        .arg("--simulate")
        .arg(dir)
        .args([
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--seed",
            &SEED.to_string(),
        ])
        .env("RUST_LOG", "warn")
        .env_remove("NOTIFY_SOCKET")
        .env_remove("WATCHDOG_USEC")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

impl Daemon {
    fn start(dir: &Path) -> Daemon {
        let port = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let crashes = Arc::new(AtomicU32::new(0));
        let other_exit = Arc::new(AtomicBool::new(false));
        let thread = {
            let (dir, stop, crashes, other_exit) = (
                dir.to_owned(),
                stop.clone(),
                crashes.clone(),
                other_exit.clone(),
            );
            std::thread::spawn(move || {
                'restart: loop {
                    let mut child = spawn(&dir, port);
                    loop {
                        if stop.load(Ordering::SeqCst) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                        if let Some(status) = child.try_wait().unwrap() {
                            if status.code() == Some(SIM_CRASH_EXIT_CODE) {
                                crashes.fetch_add(1, Ordering::SeqCst);
                                continue 'restart;
                            }
                            other_exit.store(true, Ordering::SeqCst);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            })
        };
        Daemon {
            port,
            stop,
            crashes,
            other_exit,
            thread: Some(thread),
        }
    }

    /// One request; `None` while the daemon is down (restarting after a crash).
    fn try_call(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: &str,
    ) -> Option<(u16, Value)> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).ok()?;
        let mut resp = String::new();
        s.read_to_string(&mut resp).ok()?;
        let (head, body) = resp.split_once("\r\n\r\n")?;
        let code = head.split_whitespace().nth(1)?.parse().ok()?;
        Some((code, serde_json::from_str(body).unwrap_or(Value::Null)))
    }

    fn call(&self, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, Value) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                !self.other_exit.load(Ordering::SeqCst),
                "the daemon exited unexpectedly"
            );
            if let Some(r) = self.try_call(method, path, token, body) {
                return r;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not answer {method} {path}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn token(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("token"))
        .unwrap()
        .trim()
        .to_owned()
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("state");
    (t, dir)
}

/// A session of the simulated machine whose first test began (write-ahead row) and never
/// finished: what a daemon that died mid-test leaves behind.
fn interrupted_session(
    dir: &Path,
    cores: &[u16],
) -> (SimMachine, zc_store::SessionId, zc_core::TestRequest) {
    std::fs::create_dir_all(dir).unwrap();
    let sim = SimMachine::new(SimConfig::seeded(SEED));
    let cfg = TunerConfig {
        cores_to_test: Some(cores.iter().map(|c| CoreId(*c)).collect()),
        ..TunerConfig::default()
    };
    let mut tuner = Tuner::new(cfg.clone(), sim.topology(), sim.range(), BTreeMap::new()).unwrap();
    let mut store = zc_store::Store::open(dir.join("zencurve.db")).unwrap();
    // What the --simulate daemon records for itself.
    let machine = zc_store::MachineInfo {
        cpu_model: sim.topology().cpu_model.clone(),
        bios_version: "simulated".into(),
        kernel: String::new(),
        machine_id: "simulated".into(),
    };
    let session = store
        .create_session(&cfg, &tuner.snapshot(), &machine, UnixMillis::now())
        .unwrap();
    let TunerCommand::Run(req) = tuner.next() else {
        panic!("a new session starts with a test");
    };
    store
        .begin_test(session, &req, &sim.current_boot(), UnixMillis::now())
        .unwrap();
    (sim, session, req)
}

/// The first state past `starting`.
fn started(d: &Daemon) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (_, s) = d.call("GET", "/api/status", None, "");
        if s["daemon"]["state"] != json!("starting") {
            return s;
        }
        assert!(Instant::now() < deadline, "the daemon never started: {s}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn control_needs_the_token_and_pause_needs_a_running_test() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    d.call("GET", "/api/status", None, "");
    for (method, path) in [
        ("POST", "/api/session/start"),
        ("POST", "/api/session/pause"),
        ("POST", "/api/session/resume"),
        ("POST", "/api/session/stop"),
        ("PUT", "/api/config"),
    ] {
        let (code, body) = d.call(method, path, None, "{}");
        assert_eq!(
            (code, body),
            (401, json!({ "error": "token required" })),
            "{path}"
        );
    }
    let (code, _) = d.call(
        "POST",
        "/api/session/start",
        Some("00112233445566778899aabbccddeeff"),
        "{}",
    );
    assert_eq!(code, 401);
    let (code, _) = d.call("PUT", "/api/config", Some("wrong"), "{}");
    assert_eq!(code, 401);
    let (code, body) = d.call("POST", "/api/session/pause", Some(&token(&dir)), "");
    assert_eq!(code, 409, "{body}");
    assert!(body["error"].is_string());
}

#[test]
fn a_simulated_session_survives_its_crashes_and_completes_validated() {
    let (_t, dir) = tmp();
    let cores = [0u16, 1, 2];
    let d = Daemon::start(&dir);
    let tok = token_when_ready(&d, &dir);
    let cfg = json!({ "config": { "cores_to_test": cores, "preflight": true } });
    let (code, body) = d.call("POST", "/api/session/start", Some(&tok), &cfg.to_string());
    assert_eq!(code, 200, "{body}");

    let deadline = Instant::now() + Duration::from_secs(45);
    let status = loop {
        let (_, s) = d.call("GET", "/api/status", None, "");
        match s["daemon"]["state"].as_str() {
            Some("complete") => break s,
            Some("paused" | "quarantined" | "error") => panic!("session stopped: {s}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "no completion in time: {s}");
        std::thread::sleep(Duration::from_millis(100));
    };
    // Every `*_at` is wall-clock time: clients compare them with `at`.
    let now = i64::try_from(UnixMillis::now().0).unwrap();
    for at in [
        &status["at"],
        &status["telemetry"]["at"],
        &status["session"]["created_at"],
    ] {
        let at = at.as_i64().unwrap();
        assert!(
            (now - at).abs() < 60_000,
            "{at} is not wall-clock time ({now}): {status}"
        );
    }
    assert_eq!(status["session"]["status"], json!("completed"));

    let sim = SimMachine::new(SimConfig::seeded(SEED));
    let (code, results) = d.call("GET", "/api/results?margin=2", None, "");
    assert_eq!(code, 200);
    assert_eq!(results["complete"], json!(true));
    let rows = results["cores"].as_array().unwrap();
    assert_eq!(rows.len(), cores.len(), "{results}");
    for row in rows {
        let core = CoreId(u16::try_from(row["core"].as_u64().unwrap()).unwrap());
        let limit = sim.limits(core).effective();
        let got = i32::try_from(row["validated"].as_i64().unwrap()).unwrap();
        assert!(
            (limit..=limit + TOLERANCE).contains(&got),
            "{core}: validated {got}, effective limit {limit}"
        );
        assert_eq!(row["provisional"], json!(false));
    }

    assert!(
        d.crashes.load(Ordering::SeqCst) > 0,
        "the session never crashed the machine"
    );
    let mut after = 0;
    let mut recovered = false;
    loop {
        let (_, page) = d.call(
            "GET",
            &format!("/api/events?after={after}&limit=1000"),
            None,
            "",
        );
        let events = page["events"].as_array().unwrap().clone();
        recovered |= events.iter().any(|e| {
            e["message"]
                .as_str()
                .unwrap()
                .contains("Recovering from a crash")
        });
        if events.is_empty() {
            break;
        }
        after = page["next_after"].as_i64().unwrap();
    }
    assert!(recovered, "no event tells of the recovered crash");
    // A client's ids (a stale tab after a data wipe) never move the server's log tail.
    d.call("GET", "/api/events?after=900000000", None, "");
    if let Ok(mut s) = TcpStream::connect(("127.0.0.1", d.port)) {
        let _ = s.write_all(
            b"GET /api/stream HTTP/1.1\r\nHost: localhost\r\nLast-Event-ID: 900000000\r\n\r\n",
        );
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf);
    }
    let (_, tail) = d.call("GET", "/api/events?tail=3", None, "");
    let ids: Vec<i64> = tail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![after - 2, after - 1, after], "{tail}");
    assert_eq!(tail["next_after"], json!(after));

    drop(d);
    let store = zc_store::Store::open(dir.join("zencurve.db")).unwrap();
    assert_eq!(
        store.pending().unwrap(),
        None,
        "a write-ahead row was left behind"
    );
}

/// The daemon died mid-test but the machine did not (same boot id, e.g. a systemd
/// watchdog restart): the test is re-run, nobody is charged a crash.
#[test]
fn a_daemon_restart_mid_test_is_no_crash() {
    let (_t, dir) = tmp();
    // The write-ahead row of the same (simulated) boot the restarted daemon will see.
    let (_sim, session, req) = interrupted_session(&dir, &[0, 1]);
    let d = Daemon::start(&dir);
    let deadline = Instant::now() + Duration::from_secs(20);
    let tests = loop {
        let (_, detail) = d.call("GET", &format!("/api/sessions/{}", session.0), None, "");
        let tests = detail["tests"].as_array().cloned().unwrap_or_default();
        // Newest first: the interrupted test, then its re-run.
        if tests
            .iter()
            .filter(|t| t["label"] == json!(req.label))
            .count()
            >= 2
        {
            break tests;
        }
        assert!(
            Instant::now() < deadline,
            "the interrupted step was not re-run: {detail}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let first = tests.last().unwrap();
    assert_eq!(first["id"], json!(req.id));
    assert_eq!(first["verdict"], json!("interrupted"));
    let (_, page) = d.call("GET", "/api/events?after=0&limit=1000", None, "");
    let told = page["events"].as_array().unwrap().iter().any(|e| {
        e["message"]
            .as_str()
            .unwrap()
            .contains("interrupted without a reboot")
    });
    assert!(
        told,
        "no event says the test was interrupted without a reboot"
    );
}

/// A write-ahead row nobody can read must not wedge the daemon in `error` on every start:
/// it is discarded and the session pauses with the reason, nobody penalized.
#[test]
fn an_unreadable_interrupted_test_pauses_the_session() {
    let (_t, dir) = tmp();
    interrupted_session(&dir, &[0]);
    let db = dir.join("zencurve.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE pending_test SET request_json = '{torn'", [])
        .unwrap();

    let d = Daemon::start(&dir);
    let s = started(&d);
    assert_eq!(s["daemon"]["state"], json!("paused"), "{s}");
    assert!(
        s["daemon"]["reason"]
            .as_str()
            .unwrap()
            .contains("unreadable"),
        "{s}"
    );
    assert_eq!(s["cores"][0]["crash_count"], json!(0));
    drop(d);
    let store = zc_store::Store::open(&db).unwrap();
    assert_eq!(store.pending().unwrap(), None);
}

/// A session saved by an older zencurve (older snapshot version), interrupted mid-test:
/// it is stopped with the reason, its write-ahead row dropped, and a new session starts.
#[test]
fn a_session_from_an_older_version_is_stopped_not_fatal() {
    let (_t, dir) = tmp();
    interrupted_session(&dir, &[0]);
    let db = dir.join("zencurve.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE sessions SET snapshot_json = json_set(snapshot_json, '$.version', 1)",
            [],
        )
        .unwrap();

    let d = Daemon::start(&dir);
    let deadline = Instant::now() + Duration::from_secs(20);
    let s = started(&d);
    assert_eq!(s["daemon"]["state"], json!("idle"), "{s}");
    // Still shown, with why (I8).
    assert_eq!(s["session"]["status"], json!("stopped"), "{s}");
    assert!(
        s["session"]["status_reason"]
            .as_str()
            .unwrap()
            .contains("older zencurve version"),
        "{s}"
    );
    let (code, body) = d.call("POST", "/api/session/start", Some(&token(&dir)), "{}");
    assert_eq!(code, 200, "{body}");
    // The old write-ahead row is gone: the new session's first test can begin.
    loop {
        let (_, s) = d.call("GET", "/api/status", None, "");
        match s["daemon"]["state"].as_str() {
            Some("error") => panic!("the new session cannot run: {s}"),
            Some("idle") => {}
            _ => break,
        }
        assert!(Instant::now() < deadline, "the new session never ran: {s}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A session saved on another machine is never resumed here, even mid-test.
#[test]
fn a_session_from_another_machine_is_not_resumed() {
    let (_t, dir) = tmp();
    interrupted_session(&dir, &[0]);
    rusqlite::Connection::open(dir.join("zencurve.db"))
        .unwrap()
        .execute("UPDATE sessions SET cpu_model = 'AMD Ryzen 9 9950X'", [])
        .unwrap();
    let d = Daemon::start(&dir);
    let s = started(&d);
    assert_eq!(s["daemon"]["state"], json!("idle"), "{s}");
    assert_eq!(s["session"]["status"], json!("stopped"), "{s}");
    assert!(
        s["session"]["status_reason"]
            .as_str()
            .unwrap()
            .contains("another machine"),
        "{s}"
    );
}

/// The same machine with another BIOS: the session's offsets may no longer hold.
#[test]
fn a_bios_change_pauses_the_session() {
    let (_t, dir) = tmp();
    interrupted_session(&dir, &[0]);
    rusqlite::Connection::open(dir.join("zencurve.db"))
        .unwrap()
        .execute("UPDATE sessions SET bios_version = '1001'", [])
        .unwrap();
    let d = Daemon::start(&dir);
    let s = started(&d);
    assert_eq!(s["daemon"]["state"], json!("paused"), "{s}");
    assert!(
        s["daemon"]["reason"]
            .as_str()
            .unwrap()
            .contains("BIOS changed since this session started (1001 -> simulated)"),
        "{s}"
    );
}

/// A store that cannot be opened must not crash-loop silently (I8): the daemon serves the
/// reason in state `error` and refuses to start a session.
#[test]
fn an_unopenable_store_is_an_error_state_not_a_crash_loop() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(dir.join("zencurve.db")).unwrap();
    let d = Daemon::start(&dir);
    let (_, s) = d.call("GET", "/api/status", None, "");
    assert_eq!(s["daemon"]["state"], json!("error"), "{s}");
    assert!(
        s["daemon"]["reason"]
            .as_str()
            .unwrap()
            .contains("zencurve.db"),
        "{s}"
    );
    let (code, body) = d.call("POST", "/api/session/start", Some(&token(&dir)), "{}");
    assert_eq!(code, 412, "{body}");
}

fn token_when_ready(d: &Daemon, dir: &Path) -> String {
    d.call("GET", "/api/status", None, "");
    token(dir)
}
