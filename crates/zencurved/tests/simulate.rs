//! `zencurved --simulate` end to end: the real binary, restarted like a rebooted machine
//! whenever zc-sim crashes it, driven over the HTTP API.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::wildcard_enum_match_arm
)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zc_core::{CoControl, CoreId, KernelEvents, UnixMillis};
use zc_sim::{SIM_CRASH_EXIT_CODE, SimConfig, SimMachine};
use zc_tuner::{Command as TunerCommand, Tuner, TunerConfig};

const SEED: u64 = 1;
/// The daemon's exit status after a store failure (systemd restarts it).
const STORE_FAILURE_EXIT: i32 = 70;
/// How far above (less aggressive than) its effective limit a final value may land
/// (zc-sim's scenario tolerance).
const TOLERANCE: i32 = 6;

/// The daemon, restarted after every simulated crash (exit 86) like a rebooted machine.
struct Daemon {
    port: u16,
    stop: Arc<AtomicBool>,
    crashes: Arc<AtomicU32>,
    store_exits: Arc<AtomicU32>,
    other_exit: Arc<AtomicBool>,
    /// The pairing code the latest daemon printed (`--simulate` has no console).
    code: Arc<Mutex<Option<String>>>,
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
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Keeps the newest `pairing code XXXX-XXXX-XXXX-XXXX <url>` line of `child`.
fn read_codes(child: &mut Child, code: &Arc<Mutex<Option<String>>>) {
    let Some(out) = child.stdout.take() else {
        return;
    };
    let code = code.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { return };
            if let Some(rest) = line.strip_prefix("pairing code ") {
                let c = rest.split_whitespace().next().unwrap_or_default();
                *code.lock().unwrap() = Some(c.to_owned());
            }
        }
    });
}

impl Daemon {
    fn start(dir: &Path) -> Daemon {
        let port = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let crashes = Arc::new(AtomicU32::new(0));
        let store_exits = Arc::new(AtomicU32::new(0));
        let other_exit = Arc::new(AtomicBool::new(false));
        let code = Arc::new(Mutex::new(None));
        let thread = {
            let (dir, stop, crashes, store_exits, other_exit, code) = (
                dir.to_owned(),
                stop.clone(),
                crashes.clone(),
                store_exits.clone(),
                other_exit.clone(),
                code.clone(),
            );
            std::thread::spawn(move || {
                'restart: loop {
                    let mut child = spawn(&dir, port);
                    read_codes(&mut child, &code);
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
                            // `Restart=always`, as systemd does.
                            if status.code() == Some(STORE_FAILURE_EXIT) {
                                store_exits.fetch_add(1, Ordering::SeqCst);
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
            store_exits,
            other_exit,
            code,
            thread: Some(thread),
        }
    }

    /// One request; `None` while the daemon is down (restarting after a crash).
    /// `auth`: the `Authorization` header value.
    fn try_call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: &str,
    ) -> Option<(u16, Value)> {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        let auth = auth
            .map(|t| format!("Authorization: {t}\r\n"))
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

    fn call(&self, method: &str, path: &str, auth: Option<&str>, body: &str) -> (u16, Value) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                !self.other_exit.load(Ordering::SeqCst),
                "the daemon exited unexpectedly"
            );
            if let Some(r) = self.try_call(method, path, auth, body) {
                return r;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not answer {method} {path}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The pairing code the daemon printed at start.
    fn code(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(c) = self.code.lock().unwrap().clone() {
                return c;
            }
            assert!(Instant::now() < deadline, "no pairing code printed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Pairs as the web UI does (docs/api.md, Auth) with the printed code.
    fn pair(&self, name: &str) -> Phone {
        let code = self.code();
        self.pair_with(&code, name).unwrap()
    }

    fn pair_with(&self, code: &str, name: &str) -> Result<Phone, (u16, Value)> {
        let code: String = code.chars().filter(|c| *c != '-').collect();
        let s = code.as_bytes();
        let pairing_id = sha256_hex(&[b"zc-pair-id-v1\n".as_slice(), s].concat())[..16].to_owned();
        let nonce = format!("{:032x}", UnixMillis::now().0);
        let mac = hex(&hmac(
            s,
            &[
                b"zc-pair-v1\n",
                pairing_id.as_bytes(),
                b"\n",
                nonce.as_bytes(),
                b"\n",
                name.as_bytes(),
            ],
        ));
        let body =
            json!({ "pairing_id": pairing_id, "client_nonce": nonce, "name": name, "mac": mac });
        let (status, r) = self.call("POST", "/api/pair", None, &body.to_string());
        if status != 200 {
            return Err((status, r));
        }
        let id = r["device_id"].as_str().unwrap().to_owned();
        let server_nonce = r["server_nonce"].as_str().unwrap();
        let key = hmac(
            s,
            &[
                b"zc-device-key-v1\n",
                nonce.as_bytes(),
                b"\n",
                server_nonce.as_bytes(),
            ],
        );
        assert_eq!(
            r["confirm"],
            json!(hex(&hmac(&key, &[b"zc-pair-confirm-v1\n", id.as_bytes()]))),
            "the server derived another key"
        );
        Ok(Phone {
            id,
            key,
            counter: Mutex::new(UnixMillis::now().0),
        })
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha256_hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).unwrap();
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// A paired browser: its device id, key and request counter.
struct Phone {
    id: String,
    key: [u8; 32],
    counter: Mutex<u64>,
}

impl Phone {
    /// A signed request (`Authorization: ZC1 ...`).
    fn call(&self, d: &Daemon, method: &str, target: &str, body: &str) -> (u16, Value) {
        let counter = {
            let mut c = self.counter.lock().unwrap();
            *c = (*c + 1).max(UnixMillis::now().0);
            *c
        };
        let sig = hex(&hmac(
            &self.key,
            &[
                b"zc1\n",
                method.as_bytes(),
                b"\n",
                target.as_bytes(),
                b"\n",
                counter.to_string().as_bytes(),
                b"\n",
                sha256_hex(body.as_bytes()).as_bytes(),
            ],
        ));
        let auth = format!("ZC1 {}:{counter}:{sig}", self.id);
        d.call(method, target, Some(&auth), body)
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

/// Every control endpoint, with what an attacker on the LAN can send.
const CONTROL: [(&str, &str); 12] = [
    ("POST", "/api/session/start"),
    ("POST", "/api/session/pause"),
    ("POST", "/api/session/resume"),
    ("POST", "/api/session/stop"),
    ("PUT", "/api/config"),
    ("POST", "/api/session/cores/0"),
    ("POST", "/api/session/options"),
    ("POST", "/api/power"),
    ("GET", "/api/devices"),
    ("POST", "/api/devices/pairing"),
    ("PATCH", "/api/devices/0123456789abcdef"),
    ("DELETE", "/api/devices/0123456789abcdef"),
];

#[test]
fn control_needs_a_paired_device() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    let code = d.code();
    let phone = d.pair("Pixel 8");
    // The console code is single use, and replaced.
    let Err((status, body)) = d.pair_with(&code, "Eve") else {
        panic!("a used pairing code paired again");
    };
    assert_eq!(
        (status, &body["code"]),
        (403, &json!("bad_pairing")),
        "{body}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.code() == code {
        assert!(Instant::now() < deadline, "the used code was not replaced");
        std::thread::sleep(Duration::from_millis(20));
    }
    let forged = format!(
        "ZC1 {}:{}:{}",
        phone.id,
        UnixMillis::now().0 + 60_000,
        "ab".repeat(32)
    );
    for (method, path) in CONTROL {
        for auth in [
            None,
            Some("Bearer 00112233445566778899aabbccddeeff"),
            Some(forged.as_str()),
        ] {
            let (status, body) = d.call(method, path, auth, "{}");
            assert_eq!(status, 401, "{method} {path} {auth:?}: {body}");
            assert!(body["code"].is_string(), "{body}");
        }
    }
    let (status, body) = phone.call(&d, "POST", "/api/session/pause", "{}");
    assert_eq!(status, 409, "{body}");
    let (status, body) = phone.call(&d, "GET", "/api/devices", "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["devices"][0]["name"], json!("Pixel 8"));
    assert_eq!(body["devices"][0]["current"], json!(true));
}

/// What a phone does with a session: pause, take a core out, retest another, ask for a
/// power-off when done, change its mind in the grace period, power off by hand.
#[test]
fn a_paired_phone_drives_a_session_to_power_off() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let cfg = json!({ "config": { "cores_to_test": [0, 1], "preflight": false } });
    let (status, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/options",
        r#"{"poweroff_when_done":true}"#,
    );
    assert_eq!((status, body), (200, json!({ "poweroff_when_done": true })));
    let (status, body) = phone.call(&d, "POST", "/api/session/pause", "{}");
    assert_eq!(status, 200, "{body}");

    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/cores/1",
        r#"{"action":"exclude"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/cores/0",
        r#"{"action":"retest","from":-5}"#,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/cores/1",
        r#"{"action":"retest","from":-5}"#,
    );
    assert_eq!(status, 409, "an excluded core is not retested: {body}");
    let (_, s) = d.call("GET", "/api/status", None, "");
    let core = |n: u64| {
        s["cores"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["core"] == json!(n))
            .unwrap()
            .clone()
    };
    assert_eq!(core(1)["phase"], json!("excluded"), "{s}");
    assert_eq!(core(0)["best"], Value::Null, "{s}");
    assert_eq!(s["session"]["poweroff_when_done"], json!(true), "{s}");

    let (status, body) = phone.call(&d, "POST", "/api/session/resume", "{}");
    assert_eq!(status, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (_, s) = d.call("GET", "/api/status", None, "");
        if s["wait"]["reason"] == json!("powering off") {
            break;
        }
        // (`paused` until the orchestrator picks the resumed session up.)
        assert!(
            !matches!(
                s["daemon"]["state"].as_str(),
                Some("complete" | "quarantined" | "error")
            ),
            "no power-off grace: {s}"
        );
        assert!(Instant::now() < deadline, "no completion in time: {s}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/options",
        r#"{"poweroff_when_done":false}"#,
    );
    assert_eq!(
        (status, body),
        (200, json!({ "poweroff_when_done": false }))
    );
    let (_, s) = d.call("GET", "/api/status", None, "");
    assert_eq!(s["daemon"]["state"], json!("complete"), "{s}");
    let (_, r) = d.call("GET", "/api/results", None, "");
    assert!(
        r["text"].as_str().unwrap().contains("Core 1: (excluded)"),
        "{r}"
    );

    let (status, body) = phone.call(&d, "POST", "/api/power", r#"{"action":"poweroff"}"#);
    assert_eq!(status, 202, "{body}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (_, page) = d.call("GET", "/api/events?tail=20", None, "");
        let messages: Vec<&str> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["message"].as_str())
            .collect();
        if messages.contains(&"simulated poweroff") {
            for want in [
                "Power-off cancelled by Pixel 8",
                "Power-off requested from Pixel 8",
            ] {
                let (_, all) = d.call("GET", "/api/events?tail=1000", None, "");
                assert!(all.to_string().contains(want), "no \"{want}\" in {all}");
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no simulated power-off: {messages:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_simulated_session_survives_its_crashes_and_completes_validated() {
    let (_t, dir) = tmp();
    let cores = [0u16, 1, 2];
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let cfg = json!({ "config": { "cores_to_test": cores, "preflight": true } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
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
    let (code, body) = d
        .pair("Pixel 8")
        .call(&d, "POST", "/api/session/start", "{}");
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

/// A session saved on another machine is never resumed here, even mid-test, and never
/// written to: back on its own machine it carries on.
#[test]
fn a_session_from_another_machine_is_not_resumed() {
    let (_t, dir) = tmp();
    let (sim, _, _) = interrupted_session(&dir, &[0]);
    let db = dir.join("zencurve.db");
    let set_model = |model: &str| {
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE sessions SET cpu_model = ?1", [model])
            .unwrap();
    };
    let row = || {
        let c = rusqlite::Connection::open(&db).unwrap();
        let status: String = c
            .query_row("SELECT status FROM sessions", [], |r| r.get(0))
            .unwrap();
        let pending: i64 = c
            .query_row("SELECT count(*) FROM pending_test", [], |r| r.get(0))
            .unwrap();
        (status, pending)
    };
    set_model("AMD Ryzen 9 9950X");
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
    drop(d);
    assert_eq!(
        row(),
        ("running".to_owned(), 1),
        "the other machine's session was written to"
    );

    set_model(&sim.topology().cpu_model);
    let d = Daemon::start(&dir);
    let s = started(&d);
    assert_eq!(s["session"]["status"], json!("running"), "{s}");
    assert!(
        matches!(
            s["daemon"]["state"].as_str(),
            Some("running" | "waiting" | "idle")
        ),
        "{s}"
    );
}

/// N1: a store that fails on every start must not be a silent restart loop (I8): the third
/// start stays up and says why.
#[test]
fn a_store_that_keeps_failing_ends_in_error_not_a_restart_loop() {
    let (_t, dir) = tmp();
    interrupted_session(&dir, &[0]);
    rusqlite::Connection::open(dir.join("zencurve.db"))
        .unwrap()
        .execute("UPDATE sessions SET status = 'bogus'", [])
        .unwrap();
    let d = Daemon::start(&dir);
    let deadline = Instant::now() + Duration::from_secs(20);
    let s = loop {
        let (_, s) = d.call("GET", "/api/status", None, "");
        if s["daemon"]["state"] == json!("error") {
            break s;
        }
        assert!(Instant::now() < deadline, "never settled in error: {s}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(d.store_exits.load(Ordering::SeqCst), 2, "{s}");
    let reason = s["daemon"]["reason"].as_str().unwrap();
    assert!(reason.contains("data store failed on 2 starts"), "{s}");
    assert!(
        reason.contains("bogus"),
        "the store's own error is shown: {s}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        d.store_exits.load(Ordering::SeqCst),
        2,
        "it kept restarting"
    );
}

/// N2: event streams held open by one LAN host cannot lock the owner out.
#[test]
fn idle_event_streams_do_not_lock_out_control() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    started(&d);
    let open = || {
        let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
        s.write_all(b"GET /api/stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        s
    };
    let head = |s: &mut TcpStream| {
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    };
    // The per-address stream cap, then a refusal that says when to retry.
    let mut held: Vec<TcpStream> = (0..8)
        .map(|_| {
            let mut s = open();
            assert!(head(&mut s).starts_with("HTTP/1.1 200"));
            s
        })
        .collect();
    let mut refused = open();
    let h = head(&mut refused).to_ascii_lowercase();
    assert!(
        h.starts_with("http/1.1 503") && h.contains("retry-after: 5"),
        "{h}"
    );
    held.extend((0..88).filter_map(|_| {
        TcpStream::connect(("127.0.0.1", d.port)).ok().map(|mut s| {
            let _ = s.write_all(b"GET /api/stream HTTP/1.1\r\nHost: localhost\r\n\r\n");
            s
        })
    }));
    let t = Instant::now();
    let (status, _) = d.call("GET", "/api/status", None, "");
    assert_eq!(status, 200);
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "status took {:?}",
        t.elapsed()
    );
    drop(held);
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
    let (code, body) = d
        .pair("Pixel 8")
        .call(&d, "POST", "/api/session/start", "{}");
    assert_eq!(code, 412, "{body}");
}
