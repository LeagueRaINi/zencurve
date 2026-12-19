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
    /// Set by `restart`, cleared once the old process is gone.
    restart: Arc<AtomicBool>,
    /// The pairing code the latest daemon printed (`--simulate` has no console).
    code: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

/// A port for one daemon, below the kernel's ephemeral range (32768 and up). A port the
/// kernel hands out is free only at the moment it is probed: until the daemon binds it
/// (after two restarts, in the store-failure tests) another test's daemon or any client
/// connection can be given the same one, and that daemon then exits. Here every test of
/// this process gets its own, and another test process most likely another block.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let slot = std::process::id().wrapping_mul(97).wrapping_add(n) % 10_000;
        let port = 20_000 + u16::try_from(slot).unwrap();
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn spawn(dir: &Path, port: u16, extra: &[String], env: &[(String, String)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zencurved"));
    cmd.arg("--simulate")
        .arg(dir)
        .args([
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--seed",
            &SEED.to_string(),
        ])
        .args(extra)
        .env("RUST_LOG", "warn")
        .env_remove("NOTIFY_SOCKET")
        .env_remove("WATCHDOG_USEC")
        .envs(env.iter().map(|(k, v)| (k, v)))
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
        Self::start_with(dir, &[])
    }

    fn start_with(dir: &Path, extra: &[&str]) -> Daemon {
        Self::start_env(dir, extra, &[])
    }

    /// With environment variables (the systemd watchdog).
    fn start_env(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> Daemon {
        let extra: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let port = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let crashes = Arc::new(AtomicU32::new(0));
        let store_exits = Arc::new(AtomicU32::new(0));
        let other_exit = Arc::new(AtomicBool::new(false));
        let restart = Arc::new(AtomicBool::new(false));
        let code = Arc::new(Mutex::new(None));
        let thread = {
            let (dir, stop, crashes, store_exits, other_exit, restart, code) = (
                dir.to_owned(),
                stop.clone(),
                crashes.clone(),
                store_exits.clone(),
                other_exit.clone(),
                restart.clone(),
                code.clone(),
            );
            std::thread::spawn(move || {
                'restart: loop {
                    let mut child = spawn(&dir, port, &extra, &env);
                    read_codes(&mut child, &code);
                    loop {
                        if stop.load(Ordering::SeqCst) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                        if restart.load(Ordering::SeqCst) {
                            let _ = child.kill();
                            let _ = child.wait();
                            restart.store(false, Ordering::SeqCst);
                            continue 'restart;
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
            restart,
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
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).ok()?;
        let mut resp = String::new();
        s.read_to_string(&mut resp).ok()?;
        let (head, body) = resp.split_once("\r\n\r\n")?;
        let code = head.split_whitespace().nth(1)?.parse().ok()?;
        // (A body that is not JSON, the diagnostics text: as a string.)
        let body = serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_owned()));
        Some((code, body))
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
        let (_, status) = self.call("GET", "/api/status", None, "");
        Ok(Phone {
            id,
            key,
            counter: Mutex::new(UnixMillis::now().0),
            clock: Mutex::new(Clock::of(&status["clock"])),
        })
    }

    /// Kills the running daemon (SIGKILL) and starts it again, like a systemd restart.
    fn restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
        while self.restart.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The daemon's clock as the UI tracks it: the last value seen plus local time since.
struct Clock {
    epoch: String,
    ms: u64,
    seen: Instant,
}

impl Clock {
    fn of(v: &Value) -> Clock {
        Clock {
            epoch: v["epoch"].as_str().unwrap().to_owned(),
            ms: v["ms"].as_u64().unwrap(),
            seen: Instant::now(),
        }
    }

    fn now(&self) -> u64 {
        self.ms + u64::try_from(self.seen.elapsed().as_millis()).unwrap()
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

/// A paired browser: its device id, key, request counter and the daemon's clock.
struct Phone {
    id: String,
    key: [u8; 32],
    counter: Mutex<u64>,
    clock: Mutex<Clock>,
}

impl Phone {
    /// A signed request; on `stale_time` (another daemon start) retried once with the
    /// clock the answer carries, as the UI does.
    fn call(&self, d: &Daemon, method: &str, target: &str, body: &str) -> (u16, Value) {
        let r = self.call_once(d, method, target, body);
        if r.0 == 401 && r.1["code"] == json!("stale_time") {
            *self.clock.lock().unwrap() = Clock::of(&r.1["clock"]);
            return self.call_once(d, method, target, body);
        }
        r
    }

    fn header(&self, method: &str, target: &str, body: &str) -> String {
        let counter = {
            let mut c = self.counter.lock().unwrap();
            *c = (*c + 1).max(UnixMillis::now().0);
            *c
        };
        let (epoch, t) = {
            let c = self.clock.lock().unwrap();
            (c.epoch.clone(), c.now().max(1))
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
                epoch.as_bytes(),
                b"\n",
                t.to_string().as_bytes(),
                b"\n",
                sha256_hex(body.as_bytes()).as_bytes(),
            ],
        ));
        format!("ZC1 {}:{counter}:{epoch}:{t}:{sig}", self.id)
    }

    fn call_once(&self, d: &Daemon, method: &str, target: &str, body: &str) -> (u16, Value) {
        let auth = self.header(method, target, body);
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

/// The simulated daemon's machine profile with its default `--sim-*` flags (the identity
/// `main::sim_identity` builds: board A, no CPU serial, every core rated 166).
fn sim_machine(store: &mut zc_store::Store, topo: &zc_core::Topology) -> zc_store::MachineId {
    use zc_core::identity::{
        BoardIdKind, BoardIdentity, CpuIdKind, CpuIdentity, MachineIdentity, Secret,
    };
    let identity = MachineIdentity {
        board: BoardIdentity {
            vendor: "zc-sim".into(),
            name: "Simulated board A".into(),
            id_kind: BoardIdKind::Uuid,
            id: Some(Secret::new("sim-board-A")),
        },
        cpu: CpuIdentity {
            model_name: topo.cpu_model.clone(),
            family: 0x19,
            model: 0x61,
            stepping: 2,
            id_kind: CpuIdKind::Fingerprint,
            id: Some(Secret::new(format!(
                "cppc:{}",
                vec!["166"; topo.cores.len()].join(",")
            ))),
        },
    };
    match store.identify(&identity, UnixMillis::now()).unwrap() {
        zc_store::MachineMatch::Known(id) | zc_store::MachineMatch::Created(id) => id,
        zc_store::MachineMatch::Undecided(_) => panic!("the simulated CPU's ratings changed"),
    }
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
    let mut tuner = Tuner::new(
        cfg.clone(),
        sim.topology(),
        sim.range(),
        BTreeMap::new(),
        None,
    )
    .unwrap();
    let mut store = zc_store::Store::open(dir.join("zencurve.db")).unwrap();
    // What the --simulate daemon records for itself.
    let machine = zc_store::MachineInfo {
        cpu_model: sim.topology().cpu_model.clone(),
        bios_version: "simulated".into(),
        kernel: String::new(),
        stock_fingerprint: String::new(),
    };
    let id = sim_machine(&mut store, sim.topology());
    let session = store
        .create_session(
            &cfg,
            &tuner.snapshot(),
            id,
            &machine,
            None,
            UnixMillis::now(),
        )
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
const CONTROL: [(&str, &str); 23] = [
    ("PATCH", "/api/machines/1"),
    ("POST", "/api/machine"),
    ("DELETE", "/api/machine/stock-check"),
    ("GET", "/api/diagnostics"),
    ("PUT", "/api/fans"),
    ("POST", "/api/fans/sim-pwm1/identify"),
    ("POST", "/api/fans/access"),
    ("POST", "/api/session/start"),
    ("POST", "/api/session/pause"),
    ("POST", "/api/session/resume"),
    ("POST", "/api/session/check-performance"),
    ("POST", "/api/session/validate-again"),
    ("POST", "/api/check"),
    ("DELETE", "/api/check"),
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
    // A signature of the right shape with today's clock, but not made with the key.
    let forged = phone
        .header("POST", "/api/session/start", "{}")
        .rsplit_once(':')
        .map(|(head, _)| format!("{head}:{}", "ab".repeat(32)))
        .unwrap();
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
    // DNS rebinding: a website's name in `Host` is refused, open reads included.
    let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    s.write_all(b"GET /api/status HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 421"), "{resp}");
    // Pairing takes JSON only (so a browser must preflight it), and never from a page of
    // another origin.
    let pair_status = |headers: &str| {
        let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
        s.write_all(
            format!(
                "POST /api/pair HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n{headers}Content-Length: 2\r\n\r\n{{}}",
                d.port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        resp.split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(pair_status("Content-Type: text/plain\r\n"), "415");
    assert_eq!(
        pair_status("Content-Type: application/json\r\nOrigin: http://evil.example\r\n"),
        "403"
    );
    assert_eq!(
        pair_status(&format!(
            "Content-Type: application/json\r\nOrigin: http://127.0.0.1:{}\r\n",
            d.port
        )),
        "400",
        "the UI's own origin gets as far as the body"
    );
    // The font's licence text ships with the UI.
    assert_eq!(d.call("GET", "/fonts/GeistMono-OFL.txt", None, "").0, 200);
    // The diagnostics text (refused unsigned above) for a paired device.
    let (status, text) = phone.call(&d, "GET", "/api/diagnostics", "");
    assert_eq!(status, 200, "{text}");
    let text = text.as_str().unwrap();
    assert!(
        text.contains("== Hardware probe ==") && text.contains("Core 7"),
        "{text}"
    );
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
        if s["wait"]["reason"] == json!("Powering off.") {
            assert_eq!(s["daemon"]["state"], json!("complete"), "{s}");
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
        if messages.contains(&"Simulated power-off.") {
            for want in [
                "Power-off cancelled by a paired device",
                "Power-off requested from a paired device",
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
    // A core's history names the crashes it was charged with.
    let (_, detail) = d.call(
        "GET",
        &format!("/api/sessions/{}", status["session"]["id"]),
        None,
        "",
    );
    let tests = detail["tests"].as_array().unwrap();
    assert!(
        tests
            .iter()
            .any(|t| t["verdict"] == json!("crash") && t["blamed"].is_u64()),
        "no crash was charged to a core: {detail}"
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
            b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nLast-Event-ID: 900000000\r\n\r\n",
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
        store.pending(store.machines().unwrap()[0].id).unwrap(),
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
            .contains("A test was interrupted"),
        "{s}"
    );
    assert_eq!(s["cores"][0]["crash_count"], json!(0));
    drop(d);
    let store = zc_store::Store::open(&db).unwrap();
    assert_eq!(
        store.pending(store.machines().unwrap()[0].id).unwrap(),
        None
    );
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

/// F1: a fan control thread stuck in a chip read stops the systemd watchdog's pets (the
/// daemon gets killed and `ExecStopPost` gives the fans back), while `/api/status` and
/// `/api/fans` keep answering.
#[test]
fn a_hung_fan_thread_stops_the_watchdog_but_not_status() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("notify.sock");
    let sock = std::os::unix::net::UnixDatagram::bind(&sock_path).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let d = Daemon::start_env(
        &dir,
        &[],
        &[
            ("NOTIFY_SOCKET", sock_path.to_str().unwrap()),
            ("WATCHDOG_USEC", "1000000"),
        ],
    );
    started(&d);
    let phone = d.pair("Pixel 8");
    let pets = |window: Duration| {
        let until = Instant::now() + window;
        let mut n = 0;
        let mut buf = [0u8; 256];
        while Instant::now() < until {
            if let Ok(len) = sock.recv(&mut buf)
                && buf[..len].starts_with(b"WATCHDOG=1")
            {
                n += 1;
            }
        }
        n
    };
    assert!(pets(Duration::from_secs(2)) > 0, "no pets while healthy");
    std::fs::write(dir.join("sim-fans-hang"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while pets(Duration::from_secs(2)) > 0 {
        assert!(
            Instant::now() < deadline,
            "still petting with a hung fan thread"
        );
    }
    assert_eq!(d.call("GET", "/api/status", None, "").0, 200);
    assert_eq!(d.call("GET", "/api/fans", None, "").0, 200);
    // Settings and identify are taken while the chip hangs (queued to the control thread).
    let asked = Instant::now();
    let (status, body) = phone.call(
        &d,
        "PUT",
        "/api/fans",
        r#"{"headers":{"sim-pwm2":{"mode":"fixed","fixed_pct":80}}}"#,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(
        &d,
        "PUT",
        "/api/fans",
        r#"{"headers":{"sim-pwm2":{"mode":"bios"}}}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        phone.call(&d, "POST", "/api/fans/sim-pwm1/identify", "").0,
        202
    );
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "the fan routes waited for the chip"
    );
    std::fs::remove_file(dir.join("sim-fans-hang")).unwrap();
}

/// F2: a pump that stopped pauses a session started while it is flagged, and after a
/// restart a pump known to spin before is flagged again although it never spun since.
#[test]
fn a_dead_pump_pauses_any_session_also_after_a_restart() {
    let (_t, dir) = tmp();
    let pump = |d: &Daemon| {
        let (_, f) = d.call("GET", "/api/fans", None, "");
        f["headers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == json!("sim-pwm2"))
            .unwrap()
            .clone()
    };
    let paused_by_stall = |d: &Daemon| {
        eventually("the session was not paused by the stall", 20, || {
            let (_, s) = d.call("GET", "/api/status", None, "");
            let reason = s["session"]["status_reason"].as_str().unwrap_or("");
            (
                s["session"]["status"] == json!("paused") && reason.contains("stopped"),
                s,
            )
        });
    };
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let phone = d.pair("Pixel 8");
    let fixed = r#"{"headers":{"sim-pwm2":{"mode":"fixed","fixed_pct":100}}}"#;
    assert_eq!(phone.call(&d, "PUT", "/api/fans", fixed).0, 200);
    eventually("the pump never spun", 10, || {
        let p = pump(&d);
        (p["rpm"].as_u64().is_some_and(|r| r > 0), p)
    });
    std::thread::sleep(Duration::from_secs(2));
    std::fs::write(dir.join("sim-fans-stalled"), "sim-pwm2\n").unwrap();
    eventually("the stall is not flagged", 20, || {
        let p = pump(&d);
        (p["stalled"] == json!(true), p)
    });
    let cfg = r#"{"cores_to_test":[0],"preflight":false}"#;
    assert_eq!(phone.call(&d, "PUT", "/api/config", cfg).0, 200);
    let (status, body) = phone.call(&d, "POST", "/api/session/start", "{}");
    assert_eq!(status, 200, "{body}");
    paused_by_stall(&d);
    drop(d);

    // Restarted with the pump still dead: it never spins under this process.
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    eventually(
        "a pump known to spin is not flagged after a restart",
        20,
        || {
            let p = pump(&d);
            (p["stalled"] == json!(true), p)
        },
    );
    assert_eq!(phone.call(&d, "POST", "/api/session/stop", "{}").0, 200);
    let (status, body) = phone.call(&d, "POST", "/api/session/start", "{}");
    assert_eq!(status, 200, "{body}");
    paused_by_stall(&d);
}

/// A stick that no longer takes the request counter: every signed route refuses (500,
/// nothing acted on), except pause and stop (of a session or a test run), which must
/// never wait for a dying stick.
#[test]
fn only_pause_and_stop_act_when_the_counter_cannot_be_stored() {
    let (_t, dir) = tmp();
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let phone = d.pair("Pixel 8");
    let cfg = json!({ "config": { "cores_to_test": [0], "preflight": false } });
    let (status, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(status, 200, "{body}");
    // A directory where `devices.json` goes: its replacement fails from now on.
    std::fs::remove_file(dir.join("devices.json")).unwrap();
    std::fs::create_dir(dir.join("devices.json")).unwrap();
    let acts_anyway = [
        ("POST", "/api/session/pause"),
        ("POST", "/api/session/stop"),
        ("DELETE", "/api/check"),
    ];
    for (method, path) in CONTROL {
        if acts_anyway.contains(&(method, path)) {
            continue;
        }
        let (status, body) = phone.call(&d, method, path, "{}");
        assert_eq!(status, 500, "{method} {path}: {body}");
    }
    let (_, s) = d.call("GET", "/api/status", None, "");
    assert_eq!(s["session"]["status"], json!("running"), "{s}");
    // (No test run to stop: answered, not refused for the counter.)
    let (status, body) = phone.call(&d, "DELETE", "/api/check", "");
    assert_eq!(status, 409, "{body}");
    for path in ["/api/session/pause", "/api/session/stop"] {
        let (status, body) = phone.call(&d, "POST", path, "{}");
        assert_eq!(status, 200, "{path}: {body}");
    }
    let (_, s) = d.call("GET", "/api/status", None, "");
    assert_eq!(s["session"]["status"], json!("stopped"), "{s}");
}

/// The recovery at the machine works on the running daemon: after `forget-devices` the
/// device is unpaired at once and stays so, whatever it keeps sending.
#[test]
fn forget_devices_takes_effect_on_the_running_daemon() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    assert_eq!(phone.call(&d, "GET", "/api/devices", "").0, 200);
    let out = Command::new(env!("CARGO_BIN_EXE_zencurved"))
        .arg("forget-devices")
        .arg("--simulate")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    for _ in 0..3 {
        let (status, body) = phone.call(&d, "GET", "/api/devices", "");
        assert_eq!((status, &body["code"]), (401, &json!("unpaired")), "{body}");
    }
    eventually("the removal is not logged", 5, || {
        let (_, e) = d.call("GET", "/api/events?tail=20", None, "");
        (e.to_string().contains("forget-devices"), e)
    });
    let devices: Value =
        serde_json::from_slice(&std::fs::read(dir.join("devices.json")).unwrap()).unwrap();
    assert_eq!(devices["devices"], json!([]));
}

/// I11 end to end: another board starts clean (fans on bios, default config, its own
/// kernel option) and lists the first machine's session as history; back on the first
/// board its settings and its running session return; changed ratings without a CPU
/// serial pause the session until the owner answers (`same` resumes, `new` starts a new
/// profile); a different CPU serial is a new profile without a question.
#[test]
fn each_machine_keeps_its_own_profile() {
    let (_t, dir) = tmp();
    // Every simulated test takes a minute: a started session stays running.
    let on = |board: &str, extra: &[&str]| {
        let mut args = vec!["--pace-ms", "60000", "--sim-board", board];
        args.extend_from_slice(extra);
        let d = Daemon::start_with(&dir, &args);
        let s = started(&d);
        (d, s)
    };
    let get = |d: &Daemon, path: &str| d.call("GET", path, None, "");
    let machine = |d: &Daemon| get(d, "/api/system").1["machine"].clone();
    let pump = |d: &Daemon| {
        let (_, f) = get(d, "/api/fans");
        let p = f["headers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == json!("sim-pwm2"))
            .unwrap()
            .clone();
        (p["mode"].clone(), f)
    };
    let stick_option = || dir.join("sim-kernel-option").exists();

    let (d, _) = on("A", &[]);
    let phone = d.pair("Pixel 8");
    let a = machine(&d);
    assert_eq!(a["undecided"], json!(false), "{a}");
    let pump_fixed = r#"{"headers":{"sim-pwm2":{"mode":"fixed","fixed_pct":100}}}"#;
    let (status, body) = phone.call(&d, "PUT", "/api/fans", pump_fixed);
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(&d, "POST", "/api/fans/access", r#"{"allow":true}"#);
    assert_eq!(status, 200, "{body}");
    // A value out of range is refused with the key the UI marks; an unknown key is
    // dropped with a warning of the same shape.
    let (status, body) = phone.call(
        &d,
        "PUT",
        "/api/config",
        r#"{"resume_crash_quarantine_threshold":0}"#,
    );
    assert_eq!(status, 400, "{body}");
    let errors = body["errors"].as_array().unwrap();
    assert!(
        errors.len() == 1
            && errors[0]["field"] == json!("resume_crash_quarantine_threshold")
            && errors[0]["message"].is_string(),
        "{body}"
    );
    let cfg = r#"{"cores_to_test":[0],"preflight":false,"start_offset":-10,"no_such_setting":1}"#;
    let (status, body) = phone.call(&d, "PUT", "/api/config", cfg);
    assert_eq!(status, 200, "{body}");
    let warnings = body["warnings"].as_array().unwrap();
    assert!(
        warnings.len() == 1
            && warnings[0]["field"] == json!("no_such_setting")
            && warnings[0]["message"].is_string(),
        "{body}"
    );
    let (status, body) = phone.call(&d, "POST", "/api/session/start", "{}");
    assert_eq!(status, 200, "{body}");
    let session = started(&d)["session"]["id"].clone();
    drop(d);

    // Another board: nothing of A applies.
    let (d, s) = on("B", &[]);
    let b = machine(&d);
    assert_ne!(b["id"], a["id"], "{b}");
    assert!(s["session"].is_null(), "A's session is loaded on B: {s}");
    let (mode, f) = pump(&d);
    assert_eq!(mode, json!("bios"), "{f}");
    assert_eq!(
        f["available"],
        json!(false),
        "A's kernel option is active: {f}"
    );
    assert_eq!(f["access"]["allowed"], json!(false), "{f}");
    assert!(!stick_option(), "A's kernel option stayed on the stick");
    let (_, c) = get(&d, "/api/config");
    assert_eq!(c["config"], c["defaults"], "{c}");
    assert_eq!(get(&d, "/api/results").0, 404);
    let (status, r) = get(&d, &format!("/api/results?session={session}"));
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["session_id"], session, "{r}");
    let (_, l) = get(&d, "/api/sessions");
    assert_eq!(l["sessions"][0]["machine"], a["id"], "{l}");
    let (_, l) = get(&d, &format!("/api/sessions?machine={}", b["id"]));
    assert_eq!(l["sessions"], json!([]), "{l}");
    let (_, m) = get(&d, "/api/machines");
    let rows = m["machines"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{m}");
    let row_a = rows.iter().find(|r| r["id"] == a["id"]).unwrap();
    assert_eq!(row_a["current"], json!(false), "{m}");
    assert_eq!(row_a["sessions"], json!(1), "{m}");
    assert!(row_a.get("key").is_none(), "{m}");
    let row_b = rows.iter().find(|r| r["id"] == b["id"]).unwrap();
    assert_eq!(row_b["current"], json!(true), "{m}");
    let (status, body) = phone.call(
        &d,
        "PATCH",
        &format!("/api/machines/{}", a["id"]),
        r#"{"name":"Desk PC"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["name"], json!("Desk PC"), "{body}");
    drop(d);

    // Back on A: its settings and its session, still running.
    let (d, s) = on("A", &[]);
    assert_eq!(machine(&d)["id"], a["id"]);
    assert_eq!(s["session"]["id"], session, "{s}");
    assert_eq!(s["session"]["status"], json!("running"), "{s}");
    assert_eq!(pump(&d).0, json!("fixed"));
    assert_eq!(
        get(&d, "/api/config").1["config"]["preflight"],
        json!(false)
    );
    assert!(stick_option(), "A's kernel option was not put back");
    drop(d);

    // Same board and model, other ratings, no serial: the owner decides.
    let (d, s) = on("A", &["--sim-ratings", "170"]);
    let m = machine(&d);
    assert_eq!(
        m,
        json!({ "id": a["id"], "undecided": true, "stock_check": null })
    );
    assert_eq!(s["session"]["status"], json!("paused"), "{s}");
    assert_eq!(
        s["session"]["status_reason"],
        json!(
            "The CPU's per-core ratings differ from when this session was saved: the CPU was replaced or a BIOS update changed them."
        ),
        "{s}"
    );
    assert_eq!(pump(&d).0, json!("fixed"), "the same board keeps its fans");
    assert_eq!(phone.call(&d, "POST", "/api/session/resume", "{}").0, 409);
    assert_eq!(phone.call(&d, "POST", "/api/session/start", "{}").0, 409);
    // An open page hears of the question and of its answer on the stream it already has.
    let mut stream = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    stream
        .write_all(b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut stream = BufReader::new(stream);
    let mut next_status = || -> Value {
        loop {
            let mut line = String::new();
            let n = stream.read_line(&mut line).unwrap();
            assert!(n > 0, "the event stream ended");
            let status = line
                .strip_prefix("data: ")
                .and_then(|data| serde_json::from_str::<Value>(data).ok())
                .filter(|v| v.get("daemon").is_some());
            if let Some(status) = status {
                return status;
            }
        }
    };
    assert_eq!(
        next_status()["machine"],
        json!({ "id": a["id"], "undecided": true, "stock_check": null })
    );
    let (status, body) = phone.call(&d, "POST", "/api/machine", r#"{"cpu":"same"}"#);
    assert_eq!(status, 200, "{body}");
    // (One status may have been on its way when the answer arrived.)
    let told: Vec<Value> = (0..2).map(|_| next_status()["machine"].clone()).collect();
    assert_eq!(
        told.last(),
        Some(&json!({ "id": a["id"], "undecided": false, "stock_check": null })),
        "{told:?}"
    );
    assert_eq!(
        machine(&d),
        json!({ "id": a["id"], "undecided": false, "stock_check": null })
    );
    let (status, body) = phone.call(&d, "POST", "/api/session/resume", "{}");
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(&d, "POST", "/api/machine", r#"{"cpu":"same"}"#);
    assert_eq!(status, 409, "nothing is undecided: {body}");
    drop(d);

    // Ratings changed again, and this time it is a new CPU: a clean profile.
    let (d, _) = on("A", &["--sim-ratings", "180"]);
    assert_eq!(machine(&d)["undecided"], json!(true));
    // I11: until the owner answers, nothing of the old CPU's session (it rests at -10)
    // reaches this CPU: not at a daemon restart, not by a core action, not by a stop.
    d.restart();
    started(&d);
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/cores/0",
        r#"{"action":"retest","from":-12}"#,
    );
    assert_eq!(status, 409, "{body}");
    let (status, body) = phone.call(&d, "POST", "/api/session/stop", "{}");
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(&d, "POST", "/api/machine", r#"{"cpu":"new"}"#);
    assert_eq!(status, 200, "{body}");
    let n = machine(&d);
    assert_ne!(n["id"], a["id"], "{n}");
    assert_eq!(n["undecided"], json!(false), "{n}");
    let s = get(&d, "/api/status").1;
    assert!(
        s["session"].is_null(),
        "the old CPU's session is loaded: {s}"
    );
    assert_eq!(pump(&d).0, json!("bios"));
    assert_eq!(
        get(&d, "/api/machines").1["machines"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    // What the CPU holds now is what a session that inherits its offsets starts from.
    let inherit =
        json!({ "config": { "inherit_current": true, "cores_to_test": [0], "preflight": false } });
    let (status, body) = phone.call(&d, "POST", "/api/session/start", &inherit.to_string());
    assert_eq!(status, 200, "{body}");
    let s = get(&d, "/api/status").1;
    let cores = s["cores"].as_array().unwrap();
    assert!(
        !cores.is_empty() && cores.iter().all(|c| c["baseline"] == json!(0)),
        "the old CPU's offsets were written to the new one: {s}"
    );
    drop(d);

    // CPU serials: another serial on the same board is another CPU, no question asked.
    let (d, _) = on("C", &["--sim-cpu-serial", "1111"]);
    let first = machine(&d);
    drop(d);
    let (d, _) = on("C", &["--sim-cpu-serial", "2222"]);
    let second = machine(&d);
    assert_ne!(second["id"], first["id"]);
    assert_eq!(second["undecided"], json!(false));
    // Not silently: the same board model and CPU model are known under another profile.
    let (_, log) = get(&d, "/api/events?tail=20");
    assert!(
        log.to_string()
            .contains("A new machine profile was created for this PC."),
        "{log}"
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

/// N1 through its earlier door: a store that fails before the machine is even known (its
/// profile cannot be written) is counted like every other store failure and ends in
/// `error` with the reason, not in an endless restart.
#[test]
fn a_store_that_fails_before_the_machine_is_known_ends_in_error() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(&dir).unwrap();
    drop(zc_store::Store::open(dir.join("zencurve.db")).unwrap());
    rusqlite::Connection::open(dir.join("zencurve.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER broken BEFORE INSERT ON machines
             BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
        )
        .unwrap();
    let d = Daemon::start(&dir);
    let s = eventually("never settled in error", 20, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        (s["daemon"]["state"] == json!("error"), s)
    });
    let reason = s["daemon"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("data store failed on 2 starts") && reason.contains("disk I/O error"),
        "{s}"
    );
    assert_eq!(
        s["machine"],
        json!({ "id": null, "undecided": false, "stock_check": null })
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        d.store_exits.load(Ordering::SeqCst),
        2,
        "it kept restarting"
    );
}

/// F3: a test the daemon gave up on because the store kept failing (two exits, then it
/// stays up in `error` with the test's row still there) is no crash once the owner has
/// rebooted: the row is from another boot then, but the machine never died in that test.
/// Read as a crash it would fail the system check ("the machine crashed during the
/// memory stress") and, while tuning, cost its cores a step.
#[test]
fn a_test_abandoned_over_a_store_failure_is_no_crash_after_the_reboot() {
    let (_t, dir) = tmp();
    let (sim, session, _) = interrupted_session(&dir, &[0]);
    let sql = |statement: &str| {
        rusqlite::Connection::open(dir.join("zencurve.db"))
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    };
    // The store reads, but the interrupted test cannot be recorded.
    sql("CREATE TRIGGER broken BEFORE INSERT ON test_log
         BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END");
    let d = Daemon::start(&dir);
    eventually("never settled in error", 20, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        (s["daemon"]["state"] == json!("error"), s)
    });
    assert_eq!(d.store_exits.load(Ordering::SeqCst), 2);
    drop(d);

    // The reboot (`/api/power` works in that state), after which the stick works again:
    // another boot id, `/run` empty.
    sql("DROP TRIGGER broken");
    let state = dir.join("sim-state.json");
    if !state.exists() {
        sim.persist(&dir).unwrap();
    }
    let mut machine: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    assert_eq!(machine["state"]["boot"], json!(1), "{machine}");
    machine["state"]["boot"] = json!(2);
    std::fs::write(&state, machine.to_string()).unwrap();
    std::fs::remove_dir_all(dir.join("run")).unwrap();
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let s = started(&d);
    assert_eq!(s["session"]["status"], json!("running"), "{s}");
    let (_, detail) = d.call("GET", &format!("/api/sessions/{}", session.0), None, "");
    let verdicts: Vec<&str> = detail["tests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["verdict"].as_str())
        .collect();
    assert_eq!(verdicts, ["interrupted"], "{detail}");
    assert!(
        detail["cores"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["crash_count"] == json!(0)),
        "a crash was charged: {detail}"
    );
}

/// The first real session's complaint: every Stop and Start ran the 20-minute stock check
/// again. A machine passes it once; the next session takes it over (with its stock
/// benchmark) until the owner asks for it again.
#[test]
fn the_stock_check_runs_once_per_machine_until_it_is_forgotten() {
    let (_t, dir) = tmp();
    let d = Daemon::start_with(&dir, &["--pace-ms", "400"]);
    let phone = d.pair("Pixel 8");
    let status = || d.call("GET", "/api/status", None, "").1;
    let preflights = || {
        let (_, log) = d.call("GET", "/api/events?tail=1000", None, "");
        let text = log.to_string();
        // (The line a session with a preflight opens with; the one of a session without.)
        (
            text.matches("Preflight: checking that the system is stable")
                .count(),
            text.contains("Stock check skipped"),
        )
    };
    let start = || {
        let cfg = json!({ "config": { "cores_to_test": [0] } });
        let (status, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
        assert_eq!(status, 200, "{body}");
    };
    let stop = || {
        let (status, body) = phone.call(&d, "POST", "/api/session/stop", "{}");
        assert_eq!(status, 200, "{body}");
    };
    assert_eq!(status()["machine"]["stock_check"], Value::Null);

    start();
    // Forgetting it while the session is in the check would be undone when it passes.
    let (code, body) = phone.call(&d, "DELETE", "/api/machine/stock-check", "");
    assert_eq!(code, 409, "{body}");
    let s = eventually("the stock check is not kept", 30, || {
        let s = status();
        (s["machine"]["stock_check"]["passed_at"].is_u64(), s)
    });
    let stock = s["machine"]["stock_check"]["bench"].clone();
    assert!(stock["all_core"]["score"].is_number(), "{s}");
    assert_eq!(s["session"]["bench"]["stock"], stock, "{s}");
    stop();
    assert_eq!(preflights(), (1, false));

    // The next session: no preflight, and the stock benchmark of the first.
    start();
    let s = eventually("the session did not take the stock check over", 10, || {
        let s = status();
        (s["session"]["bench"]["stock"] == stock, s)
    });
    assert_ne!(s["session"]["phase"]["kind"], json!("preflight"), "{s}");
    assert_eq!(preflights(), (1, true));
    stop();

    // "Run it again on next start."
    let (code, body) = phone.call(&d, "DELETE", "/api/machine/stock-check", "");
    assert_eq!((code, body), (200, json!({})));
    assert_eq!(status()["machine"]["stock_check"], Value::Null);
    start();
    eventually("the stock check did not run again", 10, || {
        (preflights().0 == 2, status())
    });
}

/// The owner's first session: one core validated deep and was no faster for it, because
/// it slows its own clock down there. The session finds that by its benchmarks and puts
/// the offset the core is fastest at on the sheet. Asked to, a completed session measures
/// again and completes again, and the "power off when done" of its first completion does
/// not take the machine down a second time.
#[test]
fn a_completed_session_checks_its_performance_again() {
    let (_t, dir) = tmp();
    let sim = SimConfig::seeded(SEED);
    let slow = *sim.stretch.keys().next().unwrap();
    // Two cores deep enough to say what a count is worth, and the one that stretches.
    let mut others: Vec<(i32, u16)> = sim
        .limits
        .iter()
        .filter(|(core, _)| **core != slow)
        .map(|(core, limits)| (limits.effective(), core.0))
        .collect();
    others.sort_unstable();
    let cores = [others[0].1, others[1].1, slow.0];

    let d = Daemon::start_with(&dir, &["--poweroff-grace-ms", "300"]);
    let phone = d.pair("Pixel 8");
    let check = || phone.call(&d, "POST", "/api/session/check-performance", "{}");
    let status = || d.call("GET", "/api/status", None, "").1;
    let power_offs = || {
        let (_, all) = d.call("GET", "/api/events?tail=1000", None, "");
        let events = all["events"].as_array().unwrap();
        events
            .iter()
            .filter(|e| e["message"] == json!("Simulated power-off."))
            .count()
    };
    let slow_row = || {
        let (code, results) = d.call("GET", "/api/results", None, "");
        assert_eq!(code, 200, "{results}");
        let rows = results["cores"].as_array().unwrap();
        let row = rows.iter().find(|r| r["core"] == json!(slow.0)).unwrap();
        (results["complete"].clone(), row.clone())
    };
    let completed = |what: &str| {
        eventually(what, 90, || {
            let s = status();
            let state = s["daemon"]["state"].as_str().unwrap_or_default().to_owned();
            assert!(
                !matches!(state.as_str(), "paused" | "quarantined" | "error"),
                "{what}: {s}"
            );
            (state == "complete" && s["wait"].is_null(), s)
        })
    };

    let (code, body) = check();
    assert_eq!(code, 409, "nothing has completed: {body}");
    let cfg = json!({ "config": { "cores_to_test": cores } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    let (code, body) = check();
    assert_eq!(code, 409, "the session is active: {body}");
    let on = r#"{"poweroff_when_done":true}"#;
    let (code, body) = phone.call(&d, "POST", "/api/session/options", on);
    assert_eq!(code, 200, "{body}");

    eventually("the completed session did not power off", 90, || {
        (power_offs() == 1, status())
    });
    completed("the session did not complete");
    let (complete, row) = slow_row();
    let perf = &row["perf"];
    assert_eq!(complete, json!(true), "{row}");
    assert_eq!(
        (&perf["suspect"], &perf["checked"]),
        (&json!(true), &json!(true)),
        "{row}"
    );
    let recommended = perf["recommended"]
        .as_i64()
        .unwrap_or_else(|| panic!("no recommendation: {row}\n{}", status()["session"]));
    assert!(
        recommended < 0 && recommended > row["validated"].as_i64().unwrap() + 2,
        "the recommendation is no shallower than the margin's value: {row}"
    );
    assert_eq!(row["recommended_bios"], json!(recommended), "{row}");

    // Again, on request.
    let (code, body) = check();
    assert_eq!(code, 200, "{body}");
    let s = status();
    assert_ne!(s["daemon"]["state"], json!("complete"), "{s}");
    assert_eq!(s["session"]["poweroff_when_done"], json!(false), "{s}");
    let s = completed("the performance check did not complete");
    assert_eq!(s["session"]["status"], json!("completed"), "{s}");
    let (complete, again) = slow_row();
    assert_eq!(complete, json!(true), "{again}");
    assert_eq!(again["recommended_bios"], json!(recommended), "{again}");
    assert_eq!(again["validated"], row["validated"], "{again}");
    // (Longer than the countdown.)
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(
        power_offs(),
        1,
        "the performance check powered the machine off"
    );

    // Stopped before its verdict: the session stays complete with what it had, not
    // stopped with its validated values thrown away.
    drop(d);
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let (code, body) = phone.call(&d, "POST", "/api/session/check-performance", "{}");
    assert_eq!(code, 200, "{body}");
    eventually("the performance check did not start", 10, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("running"), s)
    });
    let (code, body) = phone.call(&d, "POST", "/api/session/stop", "{}");
    assert_eq!(code, 200, "{body}");
    let s = eventually("the stopped check did not complete the session", 10, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("complete"), s)
    });
    assert_eq!(s["session"]["status"], json!("completed"), "{s}");
    let (code, results) = d.call("GET", "/api/results", None, "");
    assert_eq!(
        (code, &results["complete"]),
        (200, &json!(true)),
        "{results}"
    );
    let kept = results["cores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["core"] == json!(slow.0))
        .unwrap()
        .clone();
    assert_eq!(
        (&kept["validated"], &kept["recommended_bios"]),
        (&row["validated"], &json!(recommended)),
        "{kept}"
    );

    // A BIOS update since: these values (and the stock benchmark) are another firmware's.
    drop(d);
    let d = Daemon::start_with(&dir, &["--sim-bios", "2.0"]);
    let (code, body) = phone.call(&d, "POST", "/api/session/check-performance", "{}");
    assert_eq!(code, 409, "{body}");
    assert!(body.to_string().contains("BIOS changed"), "{body}");
}

/// A test run of the owner's ("Run a test"): `workload` on `cores` one at a time.
fn test_run(cores: &[u16], co: &Value, workload: &Value) -> String {
    json!({ "cores": cores, "co": co, "mode": "each", "workload": workload, "minutes": 1 })
        .to_string()
}

/// A test run's offsets are only ever the run's: whatever it ends with (a pass, a
/// failure, a crash the next boot records), every core gets back what it had. The
/// owner's case: values that pass Prime95 and crash the machine under light bursty load.
#[test]
fn a_test_run_gives_every_core_its_value_back_and_a_crash_is_recorded_on_the_next_boot() {
    let (_t, dir) = tmp();
    let sim = SimConfig::seeded(SEED);
    let (&core, &bursty) = sim.bursty.iter().next().unwrap();
    let sustained = sim.limits[&core].sustained;
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let run = |co: i32, workload: Value| {
        let body = test_run(&[core.0], &json!({ core.0.to_string(): co }), &workload);
        let (code, body) = phone.call(&d, "POST", "/api/check", &body);
        assert_eq!(code, 200, "{body}");
        let id = body["id"].clone();
        eventually("the test run did not end", 30, || {
            let s = d.call("GET", "/api/status", None, "").1;
            (
                s["check"]["id"] == id && s["check"]["state"] != json!("running"),
                s,
            )
        })["check"]
            .clone()
    };
    let all_back = |what: &str| {
        let (_, checks) = d.call("GET", "/api/checks", None, "");
        let current = &checks["current"];
        assert_eq!(current, &checks["checks"][0]["restore"], "{what}: {checks}");
    };
    let zencurve = json!({ "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" } });
    let prime95 =
        json!({ "kind": "stress", "spec": { "backend": "mprime", "mode": "sse", "fft": "small" } });

    let crashed = run(bursty, zencurve);
    assert_eq!(d.crashes.load(Ordering::SeqCst), 1, "{crashed}");
    assert_eq!(crashed["state"], json!("crashed"), "{crashed}");
    let reason = crashed["reason"].as_str().unwrap();
    assert!(
        reason.contains(&format!("core {} under test", core.0)),
        "{crashed}"
    );
    assert_eq!(crashed["steps"][0]["state"], json!("crashed"), "{crashed}");
    assert_eq!(
        crashed["steps"][0]["failed_cores"],
        json!([core.0]),
        "{crashed}"
    );

    let passed = run(bursty, prime95.clone());
    assert_eq!(passed["state"], json!("passed"), "{passed}");
    all_back("after a pass");

    // Two counts past its limit: a failure, never a crash.
    let failed = run(sustained - 2, prime95);
    assert_eq!(failed["state"], json!("failed"), "{failed}");
    assert_eq!(
        failed["reason"],
        json!(format!("Core {} failed.", core.0)),
        "{failed}"
    );
    all_back("after a failure");
}

/// The owner's case: a test run after the session failed a core at its sheet value (here
/// zencurve's own load crashes the machine at it, with another core loaded too and no
/// core named: a failure charged to the core alone would cap its value instead). That
/// value is not final any more, wherever it is shown, until "validate again" starts a
/// new session from the values: that one starts without the failure, and the old
/// session stays in the history as it was.
#[test]
fn a_later_failure_makes_a_value_not_final_until_it_is_validated_again() {
    let (_t, dir) = tmp();
    let sim = SimConfig::seeded(SEED);
    let (&core, &bursty) = sim.bursty.iter().next().unwrap();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let again = || phone.call(&d, "POST", "/api/session/validate-again", "{}");
    let status = || d.call("GET", "/api/status", None, "").1;
    let completed = |what: &str| {
        eventually(what, 60, || {
            let s = status();
            (s["daemon"]["state"] == json!("complete"), s)
        })
    };
    let row = |results: &Value| {
        results["cores"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["core"] == json!(core.0))
            .unwrap()
            .clone()
    };

    let (code, body) = again();
    assert_eq!(code, 412, "no session yet: {body}");
    let cfg = json!({ "config": { "cores_to_test": [core.0] } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    let first = body["session_id"].clone();
    let (code, body) = again();
    assert_eq!(code, 409, "the session is open: {body}");
    let s = completed("the session did not complete");
    assert!(
        s["session"]["validate_again_s"]
            .as_f64()
            .is_some_and(|t| t > 0.0),
        "{s}"
    );
    assert_eq!(s["session"]["contradicted_cores"], json!([]), "{s}");
    let (_, results) = d.call("GET", "/api/results", None, "");
    let value = row(&results)["recommended_bios"].as_i64().unwrap();
    assert!(
        value <= i64::from(bursty),
        "the sheet value is not one zencurve's load crashes: {results}"
    );

    let zencurve = json!({ "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" } });
    let other = if core.0 == 0 { 1 } else { 0 };
    let run = json!({
        "cores": [core.0, other],
        "co": { core.0.to_string(): value, other.to_string(): 0 },
        "mode": "together",
        "workload": zencurve,
        "minutes": 1
    })
    .to_string();
    let (code, body) = phone.call(&d, "POST", "/api/check", &run);
    assert_eq!(code, 200, "{body}");
    let run_id = body["id"].clone();
    eventually("the crash was not recorded", 30, || {
        let s = status();
        (
            s["check"]["id"] == run_id && s["check"]["state"] == json!("crashed"),
            s,
        )
    });
    let (_, results) = d.call("GET", "/api/results", None, "");
    let failed = &row(&results)["contradicted"];
    assert_eq!(
        (
            &results["contradicted_cores"],
            &failed["run_id"],
            &failed["offset"]
        ),
        (&json!([core.0]), &run_id, &json!(value)),
        "{results}"
    );
    assert!(
        results["text"]
            .as_str()
            .unwrap()
            .contains("(not final: a later test failed it)"),
        "{results}"
    );
    let s = status();
    assert_eq!(s["session"]["contradicted_cores"], json!([core.0]), "{s}");

    let (code, body) = again();
    assert_eq!(code, 200, "{body}");
    let second = body["session_id"].clone();
    assert_ne!(second, first, "{body}");
    // Every core hardens at its value again first: that is validation, never a search.
    let s = eventually("validating again did not complete", 60, || {
        let s = status();
        assert_ne!(s["session"]["phase"]["kind"], json!("searching"), "{s}");
        (s["daemon"]["state"] == json!("complete"), s)
    });
    assert_eq!(
        (
            &s["session"]["id"],
            &s["session"]["contradicted_cores"],
            &s["session"]["validated_from"]
        ),
        (&second, &json!([]), &first),
        "{s}"
    );
    assert!(s["session"]["validate_again_s"].is_f64(), "{s}");
    let (_, history) = d.call("GET", &format!("/api/results?session={first}"), None, "");
    assert_eq!(history["contradicted_cores"], json!([core.0]), "{history}");
    let (_, sessions) = d.call("GET", "/api/sessions", None, "");
    let old = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == first)
        .unwrap()
        .clone();
    assert_eq!(
        (&old["status"], &old["validated_from"]),
        (&json!("completed"), &Value::Null),
        "{sessions}"
    );
    let (_, detail) = d.call("GET", &format!("/api/sessions/{second}"), None, "");
    assert_eq!(detail["validated_from"], first, "{detail}");

    // A BIOS update since: these values are another firmware's. No estimate is offered
    // for a request that would be refused.
    drop(d);
    let d = Daemon::start_with(&dir, &["--sim-bios", "2.0"]);
    let s = eventually("the session was not loaded again", 10, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["session"]["id"] == second, s)
    });
    assert_eq!(s["session"]["validate_again_s"], Value::Null, "{s}");
    let (code, body) = phone.call(&d, "POST", "/api/session/validate-again", "{}");
    assert_eq!(code, 409, "{body}");
    assert!(body.to_string().contains("BIOS changed"), "{body}");
}

/// "Recheck these values": the session's sheet values each core alone under Prime95 AVX2
/// large until one full pass, then each core alone under zencurve's own load, then all
/// cores together, or Prime95 on a core that failed zencurve's load, at its value.
#[test]
fn a_recheck_tries_the_sessions_values_and_compares_a_failure_with_prime95() {
    let (_t, dir) = tmp();
    let sim = SimConfig::seeded(SEED);
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let recheck = |body: Value| {
        let (code, body) = phone.call(&d, "POST", "/api/check", &body.to_string());
        if code != 200 {
            return (code, body);
        }
        let id = body["id"].clone();
        let check = eventually("the recheck did not end", 30, || {
            let s = d.call("GET", "/api/status", None, "").1;
            (
                s["check"]["id"] == id && s["check"]["state"] != json!("running"),
                s,
            )
        })["check"]
            .clone();
        (code, check)
    };
    let (code, body) = recheck(json!({ "preset": "recheck" }));
    assert_eq!(code, 409, "nothing to recheck yet: {body}");

    let cfg = json!({ "config": { "cores_to_test": [0, 1] } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    eventually("the session did not complete", 60, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("complete"), s)
    });
    let (_, results) = d.call("GET", "/api/results", None, "");
    let sheet: BTreeMap<String, Value> = results["cores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["core"].to_string(), c["recommended_bios"].clone()))
        .collect();

    let (_, passed) = recheck(json!({ "preset": "recheck" }));
    assert_eq!(passed["state"], json!("passed"), "{passed}");
    assert_eq!(
        passed["co"],
        json!(sheet),
        "not the sheet's values: {passed}"
    );
    let roles: Vec<&Value> = passed["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["role"])
        .collect();
    assert_eq!(
        roles,
        [
            &json!("full_pass"),
            &json!("full_pass"),
            &json!("alone"),
            &json!("alone"),
            &json!("together")
        ],
        "{passed}"
    );
    // Each full-pass step ran until Prime95 had gone through every FFT size once.
    assert_eq!(
        (
            &passed["steps"][0]["coverage"]["full_pass"],
            &passed["steps"][1]["coverage"]["full_pass"],
            &passed["reason"]
        ),
        (&json!(true), &json!(true), &Value::Null),
        "{passed}"
    );

    // Core 0 two counts past its limit: Prime95 fails it (and may fail it while core 1
    // runs Prime95 with core 0 idle at that value; the reason then says so). It fails
    // alone too, but Prime95 caught it already: no control, and nothing runs together.
    let past = sim.limits[&CoreId(0)].sustained - 1;
    let (_, failed) = recheck(json!({ "preset": "recheck", "co": { "0": past } }));
    assert_eq!(failed["state"], json!("failed"), "{failed}");
    let steps: Vec<Value> = failed["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| json!([s["role"], s["state"], s["failed_cores"]]))
        .collect();
    let idle_failed = steps[1][1] == json!("failed");
    let second = if idle_failed {
        json!(["full_pass", "failed", [0]])
    } else {
        json!(["full_pass", "passed", []])
    };
    assert_eq!(
        steps,
        [
            json!(["full_pass", "failed", [0]]),
            second,
            json!(["alone", "failed", [0]]),
            json!(["alone", "passed", []]),
        ],
        "{failed}"
    );
    let reason = failed["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("Core 0 failed under Prime95 AVX2 large after")
            && reason.contains("Core 0 failed while core 1 ran Prime95 AVX2 large, after")
                == idle_failed,
        "{reason}"
    );
}

/// A test run and a tuning session never share the machine, and a run the owner stops
/// ends at once with every core back.
#[test]
fn a_test_run_and_a_session_exclude_each_other_and_a_stopped_run_puts_the_cores_back() {
    let (_t, dir) = tmp();
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let phone = d.pair("Pixel 8");
    let status = || d.call("GET", "/api/status", None, "").1;
    let prime95 = json!({ "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "small" } });
    let run = test_run(&[0, 1], &json!({ "0": -5, "1": -5 }), &prime95);

    let cfg = json!({ "config": { "cores_to_test": [0], "preflight": false } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    let (code, body) = phone.call(&d, "POST", "/api/check", &run);
    assert_eq!(code, 409, "a test run beside a session: {body}");
    let (code, body) = phone.call(&d, "POST", "/api/session/stop", "{}");
    assert_eq!(code, 200, "{body}");

    let (code, body) = phone.call(&d, "POST", "/api/check", &run);
    assert_eq!(code, 200, "{body}");
    let s = eventually("the test run's first step did not start", 10, || {
        let s = status();
        (
            s["test"]["label"]
                .as_str()
                .is_some_and(|l| l.contains("core 0")),
            s,
        )
    });
    assert_eq!(s["daemon"]["state"], json!("checking"), "{s}");
    let (_, checks) = d.call("GET", "/api/checks", None, "");
    assert_eq!(checks["current"]["0"], json!(-5), "{checks}");
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 409, "a session beside a test run: {body}");
    // The session's Pause and Stop are refused, and touch the run's test neither.
    for path in ["/api/session/pause", "/api/session/stop"] {
        let (code, body) = phone.call(&d, "POST", path, "{}");
        assert_eq!(code, 409, "{path}: {body}");
    }
    std::thread::sleep(Duration::from_millis(300));
    let s = status();
    assert_eq!(
        s["check"]["state"],
        json!("running"),
        "a refused stop stopped the run: {s}"
    );
    assert_eq!(s["check"]["steps"][0]["state"], json!("running"), "{s}");

    let (code, body) = phone.call(&d, "DELETE", "/api/check", "");
    assert_eq!((code, &body), (200, &json!({})), "{body}");
    let check = status()["check"].clone();
    assert_eq!(
        (&check["state"], &check["reason"]),
        (&json!("stopped"), &json!("Stopped by the owner.")),
        "{check}"
    );
    assert_eq!(
        (&check["steps"][0]["state"], &check["steps"][1]["state"]),
        (&json!("stopped"), &json!("not_run")),
        "{check}"
    );
    let (_, checks) = d.call("GET", "/api/checks", None, "");
    assert_eq!(checks["current"], check["restore"], "{checks}");
    let (code, body) = phone.call(&d, "DELETE", "/api/check", "");
    assert_eq!(code, 409, "{body}");

    // Nothing of those refused requests is left over to cancel the next session's tests.
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    let session = body["session_id"].clone();
    eventually("the new session's first test did not start", 10, || {
        let s = status();
        (s["daemon"]["state"] == json!("running"), s)
    });
    std::thread::sleep(Duration::from_millis(500));
    let (_, detail) = d.call("GET", &format!("/api/sessions/{session}"), None, "");
    assert_eq!(
        detail["tests"],
        json!([]),
        "a test of the new session ended at once: {detail}"
    );
    assert_eq!(status()["daemon"]["state"], json!("running"));
}

/// Polls `f` until it holds (`what` names it in the failure).
fn eventually(what: &str, secs: u64, mut f: impl FnMut() -> (bool, Value)) -> Value {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let (ok, v) = f();
        if ok {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}: {v}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// I10 end to end: a set pump follows its setting with or without a session (fixed, then a
/// curve); a stall only flags it without a session and pauses a running one; after a
/// SIGKILL, `release-fans` gives the headers back from the saved records alone.
#[test]
fn fans_follow_their_settings_and_a_stall_pauses_only_a_running_session() {
    let (_t, dir) = tmp();
    // Every simulated test takes a minute: a started session stays running.
    let d = Daemon::start_with(&dir, &["--pace-ms", "60000"]);
    let phone = d.pair("Pixel 8");
    let pump = |f: &Value| {
        f["headers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == json!("sim-pwm2"))
            .unwrap()
            .clone()
    };
    let (_, f) = d.call("GET", "/api/fans", None, "");
    assert_eq!(pump(&f)["mode"], json!("bios"), "{f}");
    assert!(
        f["sensors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == json!("cpu")),
        "{f}"
    );

    let (status, f) = phone.call(
        &d,
        "PUT",
        "/api/fans",
        r#"{"headers":{"sim-pwm2":{"mode":"fixed","fixed_pct":100,"name":"Pump"}}}"#,
    );
    assert_eq!(status, 200, "{f}");
    eventually("a fixed pump is not driven without a session", 10, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        let driven = s["telemetry"]["fans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["id"] == json!("sim-pwm2") && h["duty_pct"] == json!(100));
        (driven, s)
    });

    // F6: `release-fans` while the daemon runs takes the pump away behind its back. The
    // daemon sets it again within 3 s, and `/api/fans` never shows a duty the header does
    // not have for longer than that.
    let register = || -> Option<Value> {
        let regs: Value =
            serde_json::from_slice(&std::fs::read(dir.join("sim-fans.json")).ok()?).ok()?;
        Some(regs["sim-pwm2"].clone())
    };
    let release_fans = || {
        Command::new(env!("CARGO_BIN_EXE_zencurved"))
            .arg("release-fans")
            .arg("--simulate")
            .arg(&dir)
            .output()
            .unwrap()
    };
    let out = release_fans();
    assert!(out.status.success(), "{out:?}");
    let taken = Instant::now();
    let (mut back, mut wrong_since) = (None, None::<Instant>);
    while taken.elapsed() < Duration::from_secs(5) {
        let (_, f) = d.call("GET", "/api/fans", None, "");
        if let Some(reg) = register() {
            if back.is_none() && reg == json!({ "manual": true, "duty": 100 }) {
                back = Some(taken.elapsed());
            }
            if pump(&f)["duty_pct"] == reg["duty"] {
                wrong_since = None;
            } else {
                let since = *wrong_since.get_or_insert_with(Instant::now);
                assert!(
                    since.elapsed() < Duration::from_secs(3),
                    "/api/fans shows {} while the header has {reg}",
                    pump(&f)
                );
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        back.is_some_and(|t| t < Duration::from_secs(3)),
        "the pump was not set again in time: {back:?}"
    );
    let (_, log) = d.call("GET", "/api/events?tail=50", None, "");
    assert_eq!(
        log.to_string().matches("something else changed it").count(),
        1,
        "{log}"
    );

    // A curve: CPU 55 C between (40, 30 %) and (60, 100 %) asks for 82.5, rounded 83 %.
    let curve = r#"{"headers":{"sim-pwm2":{"mode":"curve","curve":{"sources":["cpu","sim-temp1"],"points":[[40,30],[60,100]]}}}}"#;
    let (status, f) = phone.call(&d, "PUT", "/api/fans", curve);
    assert_eq!(status, 200, "{f}");
    let on_the_curve = |what: &str| {
        eventually(what, 15, || {
            let (_, f) = d.call("GET", "/api/fans", None, "");
            let p = pump(&f);
            (
                p["failsafe"] == json!(false)
                    && p["target_pct"] == json!(83)
                    && p["duty_pct"] == json!(83),
                f,
            )
        });
    };
    on_the_curve("the curve does not drive the pump");
    // No sensor of the curve readable: 100 % within 12 s; back on the curve as soon as
    // one of them reads again.
    std::fs::write(
        dir.join("sim-temps.json"),
        r#"{"cpu":null,"sim-temp1":null}"#,
    )
    .unwrap();
    eventually("no failsafe without a readable sensor", 12, || {
        let (_, f) = d.call("GET", "/api/fans", None, "");
        let p = pump(&f);
        (
            p["failsafe"] == json!(true) && p["duty_pct"] == json!(100),
            f,
        )
    });
    std::fs::write(
        dir.join("sim-temps.json"),
        r#"{"cpu":null,"sim-temp1":55.0}"#,
    )
    .unwrap();
    on_the_curve("the curve did not resume when one sensor read again");
    // A pump is never driven below 20 %: not by a curve that asks for 0 % either (I10).
    let low = r#"{"headers":{"sim-pwm2":{"mode":"curve","curve":{"sources":["sim-temp1"],"points":[[60,0],[80,100]]}}}}"#;
    let (status, f) = phone.call(&d, "PUT", "/api/fans", low);
    assert_eq!(status, 200, "{f}");
    eventually("a curve drove the pump below 20 %", 15, || {
        let (_, f) = d.call("GET", "/api/fans", None, "");
        let p = pump(&f);
        (
            p["target_pct"] == json!(20) && p["duty_pct"] == json!(20),
            f,
        )
    });
    std::fs::remove_file(dir.join("sim-temps.json")).unwrap();

    let bad = r#"{"headers":{"sim-pwm2":{"mode":"curve","fixed_pct":300,"curve":{"sources":["gpu"],"points":[[60,50]]}}}}"#;
    let (status, body) = phone.call(&d, "PUT", "/api/fans", bad);
    assert_eq!(status, 400, "{body}");
    // Each error names its place (an entry of a list by index) and says in a sentence
    // what is wrong there, with the numbers and without repeating the key.
    let mut errors: Vec<(&str, &str)> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            assert_eq!(e["header"], json!("sim-pwm2"), "{body}");
            (e["field"].as_str().unwrap(), e["message"].as_str().unwrap())
        })
        .collect();
    errors.sort_unstable();
    assert_eq!(
        errors,
        [
            ("curve.points", "A curve has 2 to 8 points, not 1."),
            ("curve.sources.0", "There is no sensor \"gpu\"."),
            ("fixed_pct", "Must be between 20 and 100, not 300."),
        ],
        "{body}"
    );

    // No session: a stall is flagged and logged, nothing pauses.
    std::fs::write(dir.join("sim-fans-stalled"), "sim-pwm2\n").unwrap();
    eventually("a stall without a session is not flagged", 25, || {
        let (_, f) = d.call("GET", "/api/fans", None, "");
        (pump(&f)["stalled"] == json!(true), f)
    });
    let (_, s) = d.call("GET", "/api/status", None, "");
    assert_eq!(s["session"], Value::Null, "{s}");

    // A running session: the stall pauses it with the reason.
    std::fs::remove_file(dir.join("sim-fans-stalled")).unwrap();
    let (status, f) = phone.call(
        &d,
        "PUT",
        "/api/fans",
        r#"{"headers":{"sim-pwm2":{"mode":"fixed","fixed_pct":100}}}"#,
    );
    assert_eq!(status, 200, "{f}");
    assert_eq!(
        pump(&f)["stalled"],
        json!(false),
        "a PUT clears the stall: {f}"
    );
    let cfg = json!({ "config": { "cores_to_test": [0, 1], "preflight": false } });
    let (status, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(status, 200, "{body}");
    eventually("the session does not run", 10, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        (s["daemon"]["state"] == json!("running"), s)
    });
    std::thread::sleep(Duration::from_secs(2));
    std::fs::write(dir.join("sim-fans-stalled"), "sim-pwm2\n").unwrap();
    let s = eventually("a stalled pump did not pause the session", 25, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        (s["daemon"]["state"] == json!("paused"), s)
    });
    assert_eq!(
        s["daemon"]["reason"],
        json!("Pump stopped (0 RPM for 10 s at 100 %)."),
        "{s}"
    );

    // SIGKILL: the pump stays where it was until `release-fans` (ExecStopPost) runs.
    drop(d);
    let regs = || -> Value {
        serde_json::from_slice(&std::fs::read(dir.join("sim-fans.json")).unwrap()).unwrap()
    };
    assert_eq!(regs()["sim-pwm2"]["manual"], json!(true), "{}", regs());
    let out = release_fans();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        regs()["sim-pwm2"],
        json!({ "manual": false, "duty": 60 }),
        "back to the BIOS mode"
    );
}

/// The `sim-fans-access-needed` trigger walks the firmware-access flow the UI has to show:
/// no fan control until the kernel option is allowed, which takes a reboot to be active.
#[test]
fn the_access_trigger_needs_the_kernel_option_and_a_restart() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sim-fans-access-needed"), "").unwrap();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let (_, f) = d.call("GET", "/api/fans", None, "");
    assert_eq!(
        (&f["available"], &f["access"], &f["headers"]),
        (
            &json!(false),
            &json!({ "needed": true, "allowed": false, "active": false }),
            &json!([])
        ),
        "{f}"
    );
    let (status, access) = phone.call(&d, "POST", "/api/fans/access", r#"{"allow":true}"#);
    assert_eq!(
        (status, access),
        (
            200,
            json!({ "needed": true, "allowed": true, "active": false })
        )
    );
    d.restart();
    let (_, f) = d.call("GET", "/api/fans", None, "");
    assert_eq!(
        (&f["available"], &f["access"]),
        (
            &json!(true),
            &json!({ "needed": false, "allowed": true, "active": true })
        ),
        "{f}"
    );
    assert_eq!(f["headers"].as_array().unwrap().len(), 3, "{f}");
}

/// N7: "power off when done" survives a daemon restart inside its countdown (same boot)
/// and fires exactly once.
#[test]
fn power_off_when_done_survives_a_restart_and_fires_once() {
    let (_t, dir) = tmp();
    let d = Daemon::start_with(&dir, &["--pace-ms", "200", "--poweroff-grace-ms", "4000"]);
    let phone = d.pair("Pixel 8");
    let cfg = json!({ "config": { "cores_to_test": [0], "preflight": false } });
    let (status, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(status, 200, "{body}");
    let (status, body) = phone.call(
        &d,
        "POST",
        "/api/session/options",
        r#"{"poweroff_when_done":true}"#,
    );
    assert_eq!(status, 200, "{body}");
    eventually("no power-off countdown", 120, || {
        let (_, s) = d.call("GET", "/api/status", None, "");
        (s["wait"]["reason"] == json!("Powering off."), s)
    });
    d.restart();
    let count = || {
        let (_, all) = d.call("GET", "/api/events?tail=1000", None, "");
        all["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["message"] == json!("Simulated power-off."))
            .count()
    };
    eventually("the countdown did not go on after the restart", 15, || {
        (count() == 1, json!(count()))
    });
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(count(), 1, "powered off more than once");
}

/// M3/N9: a body that never arrives gets 408 and frees its connection.
#[test]
fn a_stalled_body_gets_408() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    started(&d);
    let mut s = TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    s.write_all(
        b"POST /api/pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 10\r\n\r\n{",
    )
    .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let t = Instant::now();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 408"), "{resp}");
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "the connection was not closed"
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
        s.write_all(b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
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
            let _ = s.write_all(b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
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

/// Round K2: on a CPU whose Curve Shaper can be written, the check runs once per machine
/// as part of its first session (a test run on the best-rated core, before the session's
/// first test, its lines in the session's log), never by itself on an idle machine; its
/// result stays on the machine profile, and the owner can run it again.
#[test]
fn the_curve_shaper_check_runs_with_the_first_session_and_again_on_demand() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sim-curve-shaper"), "").unwrap();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let checks = || d.call("GET", "/api/checks", None, "").1["checks"].clone();
    let shaper = d.call("GET", "/api/system", None, "").1["curve_shaper"].clone();
    assert_eq!(
        (&shaper["supported"], &shaper["check"]),
        (&json!(true), &Value::Null),
        "{shaper}"
    );
    // (An idle machine is never loaded by itself.)
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(checks(), json!([]));

    let cfg = json!({ "config": { "cores_to_test": [0, 1] } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    let session = body["session_id"].clone();
    eventually("the session did not complete", 60, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("complete"), s)
    });
    let verdict = |want: &'static str| {
        eventually("no Curve Shaper check result", 30, || {
            let s = d.call("GET", "/api/system", None, "").1;
            (s["curve_shaper"]["check"]["verdict"] == json!(want), s)
        })["curve_shaper"]
            .clone()
    };
    let shaper = verdict("works");
    assert_eq!(shaper["supported"], json!(true), "{shaper}");
    assert_eq!(shaper["check"]["source"], json!("simulated"), "{shaper}");
    let (baseline, reference, with_shaper) = (
        shaper["check"]["baseline_v"].as_f64().unwrap(),
        shaper["check"]["reference_v"].as_f64().unwrap(),
        shaper["check"]["shaper_v"].as_f64().unwrap(),
    );
    assert!(
        reference - baseline > 0.03 && with_shaper - baseline > 0.03,
        "{shaper}"
    );
    let runs = checks();
    let run = &runs[0];
    assert_eq!(
        (&run["preset"], &run["cores"], &run["state"]),
        (&json!("curve_shaper"), &json!([0]), &json!("passed")),
        "the best-rated core (196, the lower number of the two): {run}"
    );
    assert_eq!(
        run["curve_shaper"], shaper["check"],
        "the run keeps its own result"
    );
    let (_, events) = d.call("GET", "/api/events?tail=1000", None, "");
    assert!(
        events["events"].as_array().unwrap().iter().any(|e| {
            e["session"] == session
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("The Curve Shaper works on this CPU"))
        }),
        "the result is not in the session's log: {events}"
    );
    let (_, detail) = d.call("GET", &format!("/api/sessions/{session}"), None, "");
    let first_test = detail["tests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["started_at"].as_u64())
        .min()
        .unwrap();
    assert!(
        run["ended_at"].as_u64().unwrap() <= first_test,
        "the check ended after the session's first test: {run} {detail}"
    );
    let roles: Vec<&Value> = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["role"])
        .collect();
    assert_eq!(
        roles,
        [&json!("baseline"), &json!("reference"), &json!("shaper")]
    );

    // A CPU that ignores it, after a restart: on demand it says so; the next session does
    // not run it again.
    std::fs::write(dir.join("sim-curve-shaper"), "no_effect").unwrap();
    d.restart();
    let (code, body) = phone.call(&d, "POST", "/api/curve-shaper/check", "{}");
    assert_eq!(code, 200, "{body}");
    verdict("no_effect");
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    eventually("the second session did not complete", 60, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("complete"), s)
    });
    assert_eq!(checks().as_array().unwrap().len(), 2, "{}", checks());
}

/// A CPU whose SMU refuses Curve Shaper writes (status 0xfd, seen on a 7700X): the first
/// refusal is the machine's answer (`refused`), said once; nothing more is sent in that
/// boot; a check on demand ends with that answer; the next session does not run it again.
#[test]
fn a_refused_curve_shaper_is_the_answer_and_is_not_asked_again() {
    let (_t, dir) = tmp();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sim-curve-shaper"), "refused").unwrap();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let checks = || d.call("GET", "/api/checks", None, "").1["checks"].clone();
    let refusals = || {
        std::fs::read_to_string(dir.join("sim-curve-shaper-refusals"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let ended = |n: usize| {
        eventually("the check did not end", 30, || {
            let c = checks();
            let runs = c.as_array().unwrap();
            let ended = runs.len() == n && runs.iter().all(|r| r["state"] != json!("running"));
            (ended, c)
        })
    };
    // The first write (the 0 before the run) is refused: that is the run's answer.
    let (code, body) = phone.call(&d, "POST", "/api/curve-shaper/check", "{}");
    assert_eq!(code, 200, "{body}");
    let runs = ended(1);
    let shaper = d.call("GET", "/api/system", None, "").1["curve_shaper"].clone();
    assert_eq!(shaper["check"]["verdict"], json!("refused"), "{shaper}");
    assert_eq!(shaper["check"]["shaper_v"], Value::Null, "{shaper}");
    assert_eq!(refusals(), 1);
    assert_eq!(runs[0]["state"], json!("passed"), "{runs}");
    assert_eq!(
        runs[0]["curve_shaper"]["verdict"],
        json!("refused"),
        "{runs}"
    );
    assert!(
        runs[0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("refuses Curve Shaper changes")),
        "{runs}"
    );

    // On demand again in the same boot: it ends with the same answer, without writing.
    let (code, body) = phone.call(&d, "POST", "/api/curve-shaper/check", "{}");
    assert_eq!(code, 200, "{body}");
    ended(2);
    assert_eq!(refusals(), 1, "no Curve Shaper write once refused");
    let (_, events) = d.call("GET", "/api/events?tail=1000", None, "");
    let said = |what: &str| {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["message"].as_str().is_some_and(|m| m.contains(what)))
            .count()
    };
    assert_eq!(said("refused a Curve Shaper change"), 1, "{events}");
    assert_eq!(said("may stay at +"), 0, "{events}");
    assert_eq!(said("could not be set"), 0, "{events}");

    // The machine's first session does not run the check: its answer is on record.
    let cfg = json!({ "config": { "cores_to_test": [0, 1] } });
    let (code, body) = phone.call(&d, "POST", "/api/session/start", &cfg.to_string());
    assert_eq!(code, 200, "{body}");
    eventually("the second session did not complete", 60, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["daemon"]["state"] == json!("complete"), s)
    });
    assert_eq!(checks().as_array().unwrap().len(), 2, "{}", checks());
}

/// Round K2: the benchmark as a test run: each chosen core alone at its offset, a
/// positive one included, its measurement on the step.
#[test]
fn a_benchmark_test_run_measures_each_core_alone() {
    let (_t, dir) = tmp();
    let d = Daemon::start(&dir);
    let phone = d.pair("Pixel 8");
    let body = json!({ "cores": [2, 5], "co": { "5": 4 }, "workload": { "kind": "bench" } });
    let (code, body) = phone.call(&d, "POST", "/api/check", &body.to_string());
    assert_eq!(code, 200, "{body}");
    let run = eventually("the benchmark run did not end", 30, || {
        let s = d.call("GET", "/api/status", None, "").1;
        (s["check"]["state"] == json!("passed"), s)
    })["check"]
        .clone();
    assert_eq!(run["power_plan"], json!("balanced"), "{run}");
    for step in run["steps"].as_array().unwrap() {
        assert!(step["score"].as_f64().is_some_and(|s| s > 0.0), "{run}");
        assert!(step["effective_mhz"].as_f64().is_some(), "{run}");
        assert_eq!(step["seconds"], json!(20), "{run}");
        // (No stock benchmark on this machine yet: nothing to compare with.)
        assert_eq!(step["delta_mhz"], Value::Null, "{run}");
    }
}
