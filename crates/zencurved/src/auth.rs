//! Device pairing and signed requests (docs/api.md, Auth). Nothing secret crosses the
//! network: the pairing code reaches the browser optically, both sides derive the device
//! key, every state change carries an HMAC over method, target, counter, clock and body.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_general_category::{GeneralCategory, get_general_category};
use zc_core::UnixMillis;

use crate::shared::{ApiError, lock};

pub const MAX_DEVICES: usize = 16;
const MAX_PENDING_CODES: usize = 4;
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// The console code is replaced this often; the one it replaced stays valid for `GRACE`.
const CONSOLE_ROTATE: Duration = Duration::from_secs(5 * 60);
const CONSOLE_GRACE: Duration = Duration::from_secs(60);
/// A device key expires after this long without an accepted request.
const KEY_IDLE_MS: u64 = 30 * 24 * 3600 * 1000;
/// A signed request is good for this long around the server's clock.
const CLOCK_WINDOW_MS: u64 = 120_000;
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const MAX_INT: u64 = (1 << 53) - 1;
const FILE: &str = "devices.json";
/// Written by `zencurved forget-devices` next to `FILE`: the running daemon (or the next
/// one) removes every device, then deletes it.
const FORGET_MARKER: &str = "devices.forget";

pub const CODE_LEN: usize = 20;
/// A pairing code's secret: its normalized ASCII characters.
pub type Code = [u8; CODE_LEN];
pub type Key = [u8; 32];
type HmacSha256 = Hmac<Sha256>;

// ---------------------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------------------

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hex of exactly `N` bytes.
pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.as_bytes();
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (o, pair) in out.iter_mut().zip(s.chunks(2)) {
        let digit = |c: u8| (c as char).to_digit(16);
        let (hi, lo) = (digit(*pair.first()?)?, digit(*pair.get(1)?)?);
        *o = u8::try_from(hi * 16 + lo).ok()?;
    }
    Some(out)
}

pub fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(b)
}

fn mac(key: &[u8], parts: &[&[u8]]) -> HmacSha256 {
    let mut m = <HmacSha256 as KeyInit>::new_from_slice(key)
        .unwrap_or_else(|_| unreachable!("HMAC takes keys of any length"));
    for p in parts {
        m.update(p);
    }
    m
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Key {
    mac(key, parts).finalize().into_bytes().into()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// A decimal of ASCII digits only, no sign, no leading zero, 1 to 2^53-1.
fn canonical_int(s: &str) -> Option<u64> {
    if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|v| (1..=MAX_INT).contains(v))
}

/// Uppercase, `-` and whitespace removed; `CODE_LEN` characters of the base32 alphabet
/// (what the UI does with a typed code).
#[cfg(test)]
pub fn normalize(input: &str) -> Option<Code> {
    let chars: Vec<u8> = input
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| u8::try_from(c.to_ascii_uppercase()).unwrap_or(0))
        .collect();
    let code: Code = chars.try_into().ok()?;
    code.iter().all(|b| ALPHABET.contains(b)).then_some(code)
}

/// `XXXX-XXXX-XXXX-XXXX-XXXX`.
pub fn display(code: &Code) -> String {
    code.chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

pub fn code_str(code: &Code) -> String {
    String::from_utf8_lossy(code).into_owned()
}

pub fn new_code() -> std::io::Result<Code> {
    let raw: [u8; CODE_LEN] = random()?;
    Ok(raw.map(|b| ALPHABET[usize::from(b & 31)]))
}

pub fn pairing_id(s: &Code) -> String {
    let digest = sha256_hex(&[b"zc-pair-id-v1\n".as_slice(), s].concat());
    digest[..16].to_owned()
}

fn pair_mac(s: &Code, pairing_id: &str, client_nonce: &str, name: &str) -> HmacSha256 {
    mac(
        s,
        &[
            b"zc-pair-v1\n",
            pairing_id.as_bytes(),
            b"\n",
            client_nonce.as_bytes(),
            b"\n",
            name.as_bytes(),
        ],
    )
}

pub fn device_key(s: &Code, client_nonce: &str, server_nonce: &str) -> Key {
    hmac(
        s,
        &[
            b"zc-device-key-v1\n",
            client_nonce.as_bytes(),
            b"\n",
            server_nonce.as_bytes(),
        ],
    )
}

pub fn confirm(k: &Key, device_id: &str) -> Key {
    hmac(k, &[b"zc-pair-confirm-v1\n", device_id.as_bytes()])
}

/// What a signed request's `sig` is over (`epoch`: 8 hex, `t`: the client's clock).
#[derive(Debug, Clone, Copy)]
pub struct Stamp<'a> {
    pub counter: u64,
    pub epoch: &'a str,
    pub t: u64,
}

fn request_mac(k: &Key, method: &str, target: &str, stamp: Stamp<'_>, body: &[u8]) -> HmacSha256 {
    mac(
        k,
        &[
            b"zc1\n",
            method.as_bytes(),
            b"\n",
            target.as_bytes(),
            b"\n",
            stamp.counter.to_string().as_bytes(),
            b"\n",
            stamp.epoch.as_bytes(),
            b"\n",
            stamp.t.to_string().as_bytes(),
            b"\n",
            sha256_hex(body).as_bytes(),
        ],
    )
}

#[cfg(test)]
pub fn request_sig(k: &Key, method: &str, target: &str, stamp: Stamp<'_>, body: &[u8]) -> Key {
    request_mac(k, method, target, stamp, body)
        .finalize()
        .into_bytes()
        .into()
}

/// An add-device code XOR the first `CODE_LEN` bytes of the wrap pad (its own inverse).
pub fn wrap(k: &Key, counter: u64, code: &Code) -> Code {
    let pad = hmac(k, &[b"zc-wrap-v1\n", counter.to_string().as_bytes()]);
    let mut out = *code;
    for (o, p) in out.iter_mut().zip(pad) {
        *o ^= p;
    }
    out
}

/// 1-`max` characters after trimming; no control, format (bidi, zero-width), line or
/// paragraph separator, private-use, surrogate or unassigned characters. Device and
/// machine names (40), fan names (24).
pub fn valid_name(name: &str, max: usize) -> Result<String, ApiError> {
    let n = name.trim();
    let len = n.chars().count();
    let bad = |c: char| {
        matches!(
            get_general_category(c),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
                | GeneralCategory::PrivateUse
                | GeneralCategory::Surrogate
                | GeneralCategory::Unassigned
        )
    };
    if !(1..=max).contains(&len) || n.chars().any(bad) {
        return Err(ApiError::new(
            400,
            format!(
                "name must be 1-{max} characters without control, format, separator, private-use or unassigned characters"
            ),
        ));
    }
    Ok(n.to_owned())
}

/// A device name for tty1: printable ASCII, `?` for anything else.
pub fn ascii_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c == ' ' || c.is_ascii_graphic() {
                c
            } else {
                '?'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    name: String,
    /// Hex of the 32-byte device key.
    key: String,
    created_at: UnixMillis,
    last_seen_at: Option<UnixMillis>,
    last_counter: u64,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("id", &self.id)
            .field("key", &"<redacted>")
            .field("last_counter", &self.last_counter)
            .finish_non_exhaustive()
    }
}

impl Device {
    /// 30 days without an accepted request. A clock that reads earlier than the last use
    /// (a dead clock battery) proves nothing: nothing expires then.
    fn expired(&self, now: UnixMillis) -> bool {
        let last = self.last_seen_at.unwrap_or(self.created_at);
        now.0
            .checked_sub(last.0)
            .is_some_and(|idle| idle > KEY_IDLE_MS)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct DevicesFile {
    devices: Vec<Device>,
}

#[derive(Clone)]
struct Pending {
    code: Code,
    pairing_id: String,
    /// Valid until; `None`: the current console code.
    until: Option<Instant>,
    /// The device that registered it (add-device codes).
    issuer: Option<String>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("pairing_id", &self.pairing_id)
            .field("code", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Pending {
    fn new(code: Code, until: Option<Instant>, issuer: Option<String>) -> Self {
        Self {
            pairing_id: pairing_id(&code),
            code,
            until,
            issuer,
        }
    }

    fn valid(&self, now: Instant) -> bool {
        self.until.is_none_or(|t| t > now)
    }
}

#[derive(Debug)]
struct State {
    devices: Vec<Device>,
    console: Pending,
    console_since: Instant,
    /// The console code `console` replaced by rotation (valid until its `until`).
    previous: Option<Pending>,
    added: Vec<Pending>,
    /// `devices.json` could not be read (I8); cleared by the first successful write.
    problem: Option<String>,
    /// When `forget-devices` last took effect (tty1).
    forgot_at: Option<UnixMillis>,
    /// A `forget-devices` took effect that `take_forget_notice` has not reported yet.
    forget_notice: bool,
}

impl State {
    /// Replaces the console code every `CONSOLE_ROTATE`, counted from when it was shown
    /// (the grace of the replaced one runs from then too, however late this is called).
    fn rotate(&mut self, now: Instant) -> std::io::Result<()> {
        let elapsed = now.duration_since(self.console_since);
        if elapsed >= CONSOLE_ROTATE {
            let periods = elapsed.as_secs() / CONSOLE_ROTATE.as_secs();
            let at =
                self.console_since + CONSOLE_ROTATE * u32::try_from(periods).unwrap_or(u32::MAX);
            let mut old = Pending::new(new_code()?, None, None);
            std::mem::swap(&mut old, &mut self.console);
            // Only the code shown right before `at` gets the grace.
            old.until = Some(at + CONSOLE_GRACE);
            self.previous = (periods == 1).then_some(old);
            self.console_since = at;
        }
        if self.previous.as_ref().is_some_and(|p| !p.valid(now)) {
            self.previous = None;
        }
        self.added.retain(|p| p.valid(now));
        Ok(())
    }

    fn pending(&self) -> impl Iterator<Item = &Pending> {
        std::iter::once(&self.console)
            .chain(self.previous.iter())
            .chain(self.added.iter())
    }
}

/// Paired devices (persisted) and pairing codes (in memory).
///
/// Changes go to memory under `state`, then to disk under `io` from a snapshot taken
/// there: no file I/O happens under `state`, so a hanging stick blocks only the requests
/// that wait for their write, never a check, pause, stop or tty1.
#[derive(Debug)]
pub struct Auth {
    path: PathBuf,
    marker: PathBuf,
    /// Random per daemon start (`clock.epoch`).
    epoch: String,
    start: Instant,
    state: Mutex<State>,
    io: Mutex<()>,
    /// The marker took effect but could not be retired: it is ignored for the rest of
    /// this run (P5).
    marker_ignored: std::sync::atomic::AtomicBool,
}

/// A device row for the API.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    pub created_at: UnixMillis,
    pub last_seen_at: Option<UnixMillis>,
    pub current: bool,
}

/// What `POST /api/pair` answers.
#[derive(Debug, Clone, Serialize)]
pub struct Paired {
    pub device_id: String,
    pub server_nonce: String,
    pub confirm: String,
}

/// `clock` in `/api/status` and `stale_time` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Clock {
    pub epoch: String,
    pub ms: u64,
}

/// A parsed `Authorization: ZC1` header of a known device whose counter and clock are
/// fresh (checks 1-3, before any body is read).
pub struct Claim {
    device_id: String,
    counter: u64,
    epoch: String,
    t: u64,
    sig: [u8; 32],
    key: Key,
}

impl std::fmt::Debug for Claim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claim")
            .field("device_id", &self.device_id)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

/// An accepted signed request.
pub struct Signed {
    /// Empty for the machine's console.
    pub device_id: String,
    pub counter: u64,
    /// `None` for the machine's console: it has no key.
    key: Option<Key>,
}

impl Signed {
    /// A request of the machine's own console (the local socket): no device, no key.
    pub fn console() -> Self {
        Self {
            device_id: String::new(),
            counter: 0,
            key: None,
        }
    }
}

impl std::fmt::Debug for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signed")
            .field("device_id", &self.device_id)
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize)]
pub struct PairRequest {
    pub pairing_id: String,
    pub client_nonce: String,
    pub name: String,
    pub mac: String,
}

fn unpaired() -> ApiError {
    ApiError::new(401, "this device is not paired").with_code("unpaired")
}

fn bad_pairing() -> ApiError {
    ApiError::new(403, "pairing code not valid").with_code("bad_pairing")
}

fn stale_counter(last: u64) -> ApiError {
    ApiError::new(401, "request counter already used")
        .with_code("stale_counter")
        .with_last_counter(last)
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

/// Replaces `path` atomically and durably: temp file (0600) + fsync + rename + fsync dir.
pub(crate) fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn persist_to(path: &Path, devices: &[Device]) -> Result<(), ApiError> {
    let bytes = serde_json::to_vec(&DevicesFile {
        devices: devices.to_vec(),
    })
    .map_err(internal)?;
    write_durably(path, &bytes).map_err(|e| ApiError::new(500, format!("{}: {e}", path.display())))
}

/// `zencurved forget-devices`: every paired device removed. It only writes the marker:
/// a running daemon consumes it within a second (or at its next request), one that is
/// not running at its start, and the daemon alone writes the device list (P4). Returns
/// how many devices the file lists.
pub fn forget_all(dir: &Path) -> std::io::Result<usize> {
    let count = fs::read(dir.join(FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<DevicesFile>(&b).ok())
        .map_or(0, |f| f.devices.len());
    write_durably(&dir.join(FORGET_MARKER), b"forget-devices\n")?;
    Ok(count)
}

impl Auth {
    /// Loads `<dir>/devices.json` (unreadable or corrupt: no devices, with the reason),
    /// applies a pending `forget-devices` and draws the console code.
    pub fn open(dir: &Path) -> std::io::Result<Auth> {
        let path = dir.join(FILE);
        let (devices, problem) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<DevicesFile>(&bytes) {
                Ok(f) => (f.devices, None),
                Err(e) => {
                    let aside = path.with_extension("json.corrupt");
                    let moved = fs::rename(&path, &aside)
                        .map_or_else(|e| format!(", not set aside: {e}"), |()| String::new());
                    (
                        Vec::new(),
                        Some(format!(
                            "{} is corrupt ({e}{moved}): every device must pair again",
                            path.display()
                        )),
                    )
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => (
                Vec::new(),
                Some(format!(
                    "{} cannot be read ({e}): no device is paired until it can",
                    path.display()
                )),
            ),
        };
        if let Some(p) = &problem {
            tracing::error!("{p}");
        }
        let epoch: [u8; 4] = random()?;
        let now = Instant::now();
        let auth = Auth {
            path,
            marker: dir.join(FORGET_MARKER),
            epoch: hex(&epoch),
            start: now,
            state: Mutex::new(State {
                devices,
                console: Pending::new(new_code()?, None, None),
                console_since: now,
                previous: None,
                added: Vec::new(),
                problem,
                forgot_at: None,
                forget_notice: false,
            }),
            io: Mutex::new(()),
            marker_ignored: std::sync::atomic::AtomicBool::new(false),
        };
        auth.forget_if_asked();
        Ok(auth)
    }

    /// Why no devices were loaded, until devices can be stored again.
    pub fn problem(&self) -> Option<String> {
        lock(&self.state).problem.clone()
    }

    /// When `forget-devices` last removed every device in this run.
    pub fn forgot_at(&self) -> Option<UnixMillis> {
        lock(&self.state).forgot_at
    }

    /// Applies a pending `forget-devices`; true once per time it took effect (for the
    /// event log). Blocking (writes the file): call it off the async workers.
    pub fn take_forget_notice(&self) -> bool {
        self.forget_if_asked();
        std::mem::take(&mut lock(&self.state).forget_notice)
    }

    /// `forget-devices` asked (its marker exists): every device and add-device code goes,
    /// in memory first, then on disk. Rare and blocking; the check itself is one `stat`.
    fn forget_if_asked(&self) {
        if self.asked_to_forget() {
            let _io = lock(&self.io);
            self.forget_locked();
        }
    }

    fn asked_to_forget(&self) -> bool {
        !self
            .marker_ignored
            .load(std::sync::atomic::Ordering::SeqCst)
            && self.marker.exists()
    }

    /// The marker took effect and is still there. It must not take effect again every
    /// second (devices paired since would be removed, the log would fill): once, with one
    /// log line, it is moved aside or, failing that, ignored until the daemon restarts.
    fn retire_marker(&self, why: &str) {
        let aside = self.marker.with_extension("forget.stuck");
        match fs::rename(&self.marker, &aside) {
            Ok(()) => tracing::error!(
                "{}: {why}; moved aside to {}",
                self.marker.display(),
                aside.display()
            ),
            Err(e) => {
                self.marker_ignored
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(
                    "{}: {why}, and it cannot be moved aside ({e}): forget-devices is ignored until the daemon restarts",
                    self.marker.display()
                );
            }
        }
    }

    /// `forget_if_asked` with `io` held.
    fn forget_locked(&self) {
        if !self.asked_to_forget() {
            return;
        }
        {
            let mut st = lock(&self.state);
            st.devices.clear();
            st.added.clear();
            st.forgot_at = Some(UnixMillis::now());
            st.forget_notice = true;
        }
        tracing::warn!("forget-devices: every paired device was removed");
        match persist_to(&self.path, &[]) {
            Ok(()) => {
                lock(&self.state).problem = None;
                // Only once the empty list is on disk: until then a restart still sees it.
                if let Err(e) = fs::remove_file(&self.marker) {
                    self.retire_marker(&format!("it cannot be removed ({e})"));
                }
            }
            // The marker stays for the next start, but not to be applied every second.
            Err(e) => {
                self.marker_ignored
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(
                    "forget-devices: the empty device list could not be stored ({}); it is applied again when the daemon restarts",
                    e.message
                );
            }
        }
    }

    /// Writes the devices as memory holds them now, expired ones removed (after a pending
    /// `forget-devices`). Blocking: off the async workers.
    pub fn persist(&self) -> Result<(), ApiError> {
        let _io = lock(&self.io);
        self.forget_locked();
        let devices = {
            let mut st = lock(&self.state);
            let now = UnixMillis::now();
            st.devices.retain(|d| !d.expired(now));
            st.devices.clone()
        };
        persist_to(&self.path, &devices)?;
        lock(&self.state).problem = None;
        Ok(())
    }

    fn known(&self, id: &str) -> bool {
        lock(&self.state).devices.iter().any(|d| d.id == id)
    }

    /// The daemon's clock for signed requests.
    pub fn clock(&self) -> Clock {
        Clock {
            epoch: self.epoch.clone(),
            ms: self.now_ms(),
        }
    }

    pub fn now_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The console's pairing code now (rotated every 5 minutes).
    pub fn console_code(&self) -> Code {
        let mut st = lock(&self.state);
        if let Err(e) = st.rotate(Instant::now()) {
            tracing::error!("rotating the pairing code: {e}");
        }
        st.console.code
    }

    /// (name, last seen) of every paired device, for tty1.
    pub fn devices(&self) -> Vec<(String, Option<UnixMillis>)> {
        lock(&self.state)
            .devices
            .iter()
            .map(|d| (d.name.clone(), d.last_seen_at))
            .collect()
    }

    /// `POST /api/pair`. Blocking (writes the file).
    pub fn pair(&self, req: &PairRequest, now: Instant) -> Result<Paired, ApiError> {
        let name = valid_name(&req.name, 40)?;
        let client_nonce = req.client_nonce.to_ascii_lowercase();
        if unhex::<16>(&client_nonce).is_none() {
            return Err(ApiError::new(400, "client_nonce must be 32 hex characters"));
        }
        self.forget_if_asked();
        let mut st = lock(&self.state);
        st.rotate(now).map_err(internal)?;
        let sent = unhex::<32>(&req.mac);
        let matched = sent.and_then(|sent| {
            st.pending()
                .filter(|p| p.valid(now) && p.pairing_id == req.pairing_id)
                .find(|p| {
                    pair_mac(&p.code, &p.pairing_id, &client_nonce, &req.name)
                        .verify_slice(&sent)
                        .is_ok()
                })
                .map(|p| p.code)
        });
        let Some(code) = matched else {
            return Err(bad_pairing());
        };
        // Expired devices free their slots (never-used ones too).
        let today = UnixMillis::now();
        st.devices.retain(|d| !d.expired(today));
        if st.devices.len() >= MAX_DEVICES {
            return Err(
                ApiError::new(409, "16 devices are paired: remove one first")
                    .with_code("device_limit"),
            );
        }
        let device_id = hex(&random::<8>().map_err(internal)?);
        let server_nonce = hex(&random::<16>().map_err(internal)?);
        let key = device_key(&code, &client_nonce, &server_nonce);
        st.devices.push(Device {
            id: device_id.clone(),
            name,
            key: hex(&key),
            created_at: today,
            last_seen_at: None,
            last_counter: 0,
        });
        // Single use, consumed under the lock that matched it.
        if st.console.code == code {
            st.console = Pending::new(new_code().map_err(internal)?, None, None);
            st.console_since = now;
        }
        if st.previous.as_ref().is_some_and(|p| p.code == code) {
            st.previous = None;
        }
        st.added.retain(|p| p.code != code);
        drop(st);
        if let Err(e) = self.persist() {
            lock(&self.state).devices.retain(|d| d.id != device_id);
            return Err(e);
        }
        if !self.known(&device_id) {
            // `forget-devices` ran meanwhile.
            return Err(bad_pairing());
        }
        Ok(Paired {
            confirm: hex(&confirm(&key, &device_id)),
            device_id,
            server_nonce,
        })
    }

    /// Checks 1-3 of a signed request, before any body is read.
    pub fn claim(&self, header: Option<&str>, now_ms: u64) -> Result<Claim, ApiError> {
        let rest = header
            .and_then(|h| h.strip_prefix("ZC1 "))
            .ok_or_else(unpaired)?;
        let mut parts = rest.split(':');
        let (Some(id), Some(counter), Some(epoch), Some(t), Some(sig), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(unpaired());
        };
        let (Some(counter), Some(t), Some(sig)) =
            (canonical_int(counter), canonical_int(t), unhex::<32>(sig))
        else {
            return Err(unpaired());
        };
        self.forget_if_asked();
        let st = lock(&self.state);
        // Expired: refused; the row goes with the next write (never before a signature
        // was checked).
        let Some(device) = st
            .devices
            .iter()
            .find(|d| d.id == id && !d.expired(UnixMillis::now()))
        else {
            return Err(unpaired());
        };
        if counter <= device.last_counter {
            return Err(stale_counter(device.last_counter));
        }
        if epoch != self.epoch || t.abs_diff(now_ms) > CLOCK_WINDOW_MS {
            return Err(ApiError::new(401, "request time is not current")
                .with_code("stale_time")
                .with_clock(Clock {
                    epoch: self.epoch.clone(),
                    ms: now_ms,
                }));
        }
        Ok(Claim {
            device_id: device.id.clone(),
            counter,
            epoch: epoch.to_owned(),
            t,
            sig,
            key: unhex::<32>(&device.key).ok_or_else(unpaired)?,
        })
    }

    /// Checks 4-5: the signature over the body, then the counter on disk before the
    /// request may act. `durable`: false for pause and stop, which act with the counter in
    /// memory; their caller stores it afterwards (`persist`), so that a full, dying or
    /// hanging stick never holds them up. Neither a failed check nor a failed write moves
    /// the counter. Blocking when `durable` (fsync): call it off the async workers.
    pub fn accept(
        &self,
        claim: Claim,
        method: &str,
        target: &str,
        body: &[u8],
        durable: bool,
    ) -> Result<Signed, ApiError> {
        let stamp = Stamp {
            counter: claim.counter,
            epoch: &claim.epoch,
            t: claim.t,
        };
        if request_mac(&claim.key, method, target, stamp, body)
            .verify_slice(&claim.sig)
            .is_err()
        {
            return Err(ApiError::new(401, "bad request signature").with_code("bad_signature"));
        }
        let before = {
            let mut st = lock(&self.state);
            // Re-checked under the lock: a concurrent request of the same device may have
            // won.
            let Some(d) = st.devices.iter_mut().find(|d| d.id == claim.device_id) else {
                return Err(unpaired());
            };
            if claim.counter <= d.last_counter {
                return Err(stale_counter(d.last_counter));
            }
            let before = (d.last_counter, d.last_seen_at);
            d.last_counter = claim.counter;
            // Never backwards (a clock corrected back must not age a device).
            let now = UnixMillis::now();
            d.last_seen_at = Some(d.last_seen_at.map_or(now, |s| s.max(now)));
            before
        };
        if durable {
            if let Err(e) = self.persist() {
                let mut st = lock(&self.state);
                if let Some(d) = st
                    .devices
                    .iter_mut()
                    .find(|d| d.id == claim.device_id && d.last_counter == claim.counter)
                {
                    (d.last_counter, d.last_seen_at) = before;
                }
                return Err(e);
            }
            if !self.known(&claim.device_id) {
                return Err(unpaired());
            }
        }
        Ok(Signed {
            device_id: claim.device_id,
            counter: claim.counter,
            key: Some(claim.key),
        })
    }

    fn row(d: &Device, current: &str) -> DeviceRow {
        DeviceRow {
            id: d.id.clone(),
            name: d.name.clone(),
            created_at: d.created_at,
            last_seen_at: d.last_seen_at,
            current: d.id == current,
        }
    }

    pub fn list(&self, current: &str) -> Vec<DeviceRow> {
        lock(&self.state)
            .devices
            .iter()
            .map(|d| Self::row(d, current))
            .collect()
    }

    /// Blocking (writes the file).
    pub fn rename(&self, id: &str, name: &str, current: &str) -> Result<DeviceRow, ApiError> {
        let name = valid_name(name, 40)?;
        let old = {
            let mut st = lock(&self.state);
            let d = st
                .devices
                .iter_mut()
                .find(|d| d.id == id)
                .ok_or_else(|| ApiError::new(404, format!("no device {id}")))?;
            std::mem::replace(&mut d.name, name.clone())
        };
        let written = self.persist();
        let mut st = lock(&self.state);
        let d = st
            .devices
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| ApiError::new(404, format!("no device {id}")))?;
        if let Err(e) = written {
            if d.name == name {
                d.name = old;
            }
            return Err(e);
        }
        Ok(Self::row(d, current))
    }

    /// Revokes `id` (at once in memory) and drops the add-device codes it registered.
    /// Blocking (writes the file).
    pub fn revoke(&self, id: &str) -> Result<(), ApiError> {
        {
            let mut st = lock(&self.state);
            let i = st
                .devices
                .iter()
                .position(|d| d.id == id)
                .ok_or_else(|| ApiError::new(404, format!("no device {id}")))?;
            st.devices.remove(i);
            st.added.retain(|p| p.issuer.as_deref() != Some(id));
        }
        self.persist()
    }

    /// `POST /api/devices/pairing`: an add-device code wrapped with the sender's key.
    /// Returns its pairing id and expiry.
    pub fn register(
        &self,
        by: &Signed,
        wrapped: &str,
        now: Instant,
    ) -> Result<(String, UnixMillis), ApiError> {
        let wrapped = unhex::<CODE_LEN>(wrapped).ok_or_else(|| {
            ApiError::new(
                400,
                format!("wrapped must be {} hex characters", 2 * CODE_LEN),
            )
        })?;
        let Some(key) = &by.key else {
            return Err(ApiError::new(
                409,
                "The machine's console cannot add a device: scan the code on its screen with the new device.",
            ));
        };
        let code = wrap(key, by.counter, &wrapped);
        if !code.iter().all(|b| ALPHABET.contains(b)) {
            return Err(ApiError::new(
                400,
                "the unwrapped bytes are not a pairing code",
            ));
        }
        let mut st = lock(&self.state);
        // Revoked or forgotten since its request was accepted (P3): a removed device
        // must not leave a code behind.
        if !st.devices.iter().any(|d| d.id == by.device_id) {
            return Err(unpaired());
        }
        st.rotate(now).map_err(internal)?;
        if st.pending().any(|p| p.code == code) {
            return Err(ApiError::new(400, "this pairing code is already pending"));
        }
        if st.added.len() >= MAX_PENDING_CODES {
            return Err(ApiError::new(409, "4 pairing codes are already pending")
                .with_code("too_many_codes"));
        }
        let ms = u64::try_from(CODE_TTL.as_millis()).unwrap_or(u64::MAX);
        let expires_at = UnixMillis(UnixMillis::now().0.saturating_add(ms));
        let p = Pending::new(code, Some(now + CODE_TTL), Some(by.device_id.clone()));
        let id = p.pairing_id.clone();
        st.added.push(p);
        Ok((id, expires_at))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CODE: &str = "K7QF-2M5X-PD4T-HW3A-Z6BN";
    const EPOCH: &str = "9f3a1c20";
    const CLIENT_NONCE: &str = "000102030405060708090a0b0c0d0e0f";
    const SERVER_NONCE: &str = "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff";

    fn stamp(counter: u64, t: u64) -> Stamp<'static> {
        Stamp {
            counter,
            epoch: EPOCH,
            t,
        }
    }

    /// Every value of the docs/api.md test vector table.
    #[test]
    fn the_contract_test_vectors_hold() {
        let s = normalize(CODE).unwrap();
        assert_eq!(normalize(" k7qf 2m5x-pd4t-hw3a-z6bn "), Some(s));
        let id = pairing_id(&s);
        assert_eq!(id, "6aaf215b6b978af4");
        let m: Key = pair_mac(&s, &id, CLIENT_NONCE, "Pixel 8")
            .finalize()
            .into_bytes()
            .into();
        assert_eq!(
            hex(&m),
            "2e210134ab67f1ab84b20ee2b37f2cc29137049b6471576e9f6e3627e51309e4"
        );
        let k = device_key(&s, CLIENT_NONCE, SERVER_NONCE);
        assert_eq!(
            hex(&k),
            "972535063f3ef939055edbddef9bff9cf64265533cd3d4a898f491b23dccdd78"
        );
        assert_eq!(
            hex(&confirm(&k, "0123456789abcdef")),
            "db8a0ff9e5b3e5a9c553abfcddd718ff29d12911e4f653cdabf2b4f741427028"
        );
        assert_eq!(
            hex(&request_sig(
                &k,
                "POST",
                "/api/session/pause",
                stamp(1_765_750_142_500, 86_400_000),
                b"{}"
            )),
            "410fff82938fb30a71c4ba6f9f31774ed3fb13113e99105d2b2b40f5602d4018"
        );
        assert_eq!(
            hex(&request_sig(
                &k,
                "GET",
                "/api/devices",
                stamp(1_765_750_142_501, 86_401_000),
                b""
            )),
            "22eda9d63d179f981bf8b12a590778a32389d89e722fe1431700002caadd03c8"
        );
        let new = normalize("ZENC2URVE5PAIR7QCODE").unwrap();
        let wrapped = wrap(&k, 1_765_750_142_502, &new);
        assert_eq!(hex(&wrapped), "e230566ad246134039e579b97b7d3e3040fca9c4");
        assert_eq!(
            wrap(&k, 1_765_750_142_502, &wrapped),
            new,
            "wrapping round-trips"
        );
        assert_eq!(
            hex(&request_sig(
                &k,
                "POST",
                "/api/devices/pairing",
                stamp(1_765_750_142_502, 86_402_000),
                br#"{"wrapped":"e230566ad246134039e579b97b7d3e3040fca9c4"}"#
            )),
            "fb13b7eaef998648f874f19848f03ca97d89b6e62d7a8f823ec11137d6164b4c"
        );
        assert_eq!(pairing_id(&new), "8f3ed97479948a61");
    }

    fn pair_request(code: &Code, name: &str) -> PairRequest {
        let id = pairing_id(code);
        let nonce = hex(&random::<16>().unwrap());
        let m: Key = pair_mac(code, &id, &nonce, name)
            .finalize()
            .into_bytes()
            .into();
        PairRequest {
            pairing_id: id,
            client_nonce: nonce,
            name: name.into(),
            mac: hex(&m),
        }
    }

    /// A client that pairs with `code` (as the UI does); returns (device id, key).
    fn pair(auth: &Auth, code: &Code, name: &str, now: Instant) -> Result<(String, Key), ApiError> {
        let req = pair_request(code, name);
        let p = auth.pair(&req, now)?;
        let k = device_key(code, &req.client_nonce, &p.server_nonce);
        assert_eq!(p.confirm, hex(&confirm(&k, &p.device_id)));
        Ok((p.device_id, k))
    }

    /// The header the UI sends, against `auth`'s clock at `t`.
    fn header(
        auth: &Auth,
        id: &str,
        k: &Key,
        counter: u64,
        t: u64,
        target: &str,
        body: &[u8],
    ) -> String {
        let epoch = auth.clock().epoch;
        let st = Stamp {
            counter,
            epoch: &epoch,
            t,
        };
        let sig = hex(&request_sig(k, "POST", target, st, body));
        format!("ZC1 {id}:{counter}:{epoch}:{t}:{sig}")
    }

    fn send(
        auth: &Auth,
        h: &str,
        target: &str,
        body: &[u8],
        now_ms: u64,
    ) -> Result<Signed, ApiError> {
        let claim = auth.claim(Some(h), now_ms)?;
        auth.accept(claim, "POST", target, body, true)
    }

    #[test]
    fn signed_requests_refuse_every_replay_forgery_and_stale_clock() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t0 = Instant::now();
        let console = auth.console_code();
        let (id, k) = pair(&auth, &console, "Pixel 8", t0).unwrap();
        let now = 1_000_000;
        let pause = |c: u64, t: u64| header(&auth, &id, &k, c, t, "/api/session/pause", b"{}");

        send(&auth, &pause(5, now), "/api/session/pause", b"{}", now).unwrap();
        // Replayed counter refused.
        let e = send(&auth, &pause(5, now), "/api/session/pause", b"{}", now).unwrap_err();
        assert_eq!((e.code, e.last_counter()), (Some("stale_counter"), Some(5)));
        // A bad signature does not move the counter: 6 still works afterwards.
        let forged = header(&auth, &id, &k, 6, now, "/api/session/stop", b"{}");
        let e = send(&auth, &forged, "/api/session/pause", b"{}", now).unwrap_err();
        assert_eq!(e.code, Some("bad_signature"));
        // Non-canonical numbers are not this protocol.
        for bad in ["+6", "06", " 6", "6 ", "0", "9007199254740992"] {
            let h = pause(6, now).replacen(":6:", &format!(":{bad}:"), 1);
            assert_eq!(
                auth.claim(Some(&h), now).unwrap_err().code,
                Some("unpaired"),
                "{bad}"
            );
        }
        // A request older than 120 s (sent, never processed) is refused; the answer
        // carries the clock and the one retry with it works.
        let e = send(
            &auth,
            &pause(6, now),
            "/api/session/pause",
            b"{}",
            now + 120_001,
        )
        .unwrap_err();
        assert_eq!(e.code, Some("stale_time"));
        let clock = e.clock().cloned().unwrap();
        assert_eq!(
            clock,
            Clock {
                epoch: auth.clock().epoch,
                ms: now + 120_001
            }
        );
        send(
            &auth,
            &pause(6, clock.ms),
            "/api/session/pause",
            b"{}",
            clock.ms,
        )
        .unwrap();
        // Another daemon start (another epoch): refused, counter intact on disk.
        let auth = Auth::open(dir.path()).unwrap();
        let e = auth.claim(Some(&pause(6, now)), now).unwrap_err();
        assert_eq!(e.last_counter(), Some(6), "the counter survives a restart");
        let e = auth.claim(Some(&header(&auth, &id, &k, 7, now, "/x", b"")), now);
        assert!(e.is_ok(), "a fresh request with the new epoch works");
        // Signed against the previous start's epoch.
        assert_eq!(
            auth.claim(Some(&pause(7, now)), now).unwrap_err().code,
            Some("stale_time")
        );
    }

    #[test]
    fn codes_are_single_use_expire_and_go_with_their_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t0 = Instant::now();
        let console = auth.console_code();
        let req = pair_request(&console, "Pixel 8");
        auth.pair(&req, t0).unwrap();
        // The captured request replayed after the real one.
        assert_eq!(auth.pair(&req, t0).unwrap_err().code, Some("bad_pairing"));
        assert_ne!(
            auth.console_code(),
            console,
            "a used console code is replaced"
        );

        let (id, k) = pair(&auth, &auth.console_code(), "Laptop", t0).unwrap();
        let register = |counter: u64, code: &Code| {
            let h = header(&auth, &id, &k, counter, 1000, "/api/devices/pairing", b"");
            let by = send(&auth, &h, "/api/devices/pairing", b"", 1000).unwrap();
            auth.register(&by, &hex(&wrap(&k, counter, code)), t0)
        };
        let new = normalize("ZENC2URVE5PAIR7QCODE").unwrap();
        let (pid, _) = register(7, &new).unwrap();
        assert_eq!(pid, pairing_id(&new));
        assert_eq!(
            register(8, &new).unwrap_err().status,
            400,
            "already pending"
        );
        pair(&auth, &new, "Tablet", t0).unwrap();
        assert_eq!(
            pair(&auth, &new, "Tablet", t0).unwrap_err().code,
            Some("bad_pairing")
        );

        let late = normalize("ABCDEFGHIJKLMNOPQRST").unwrap();
        register(9, &late).unwrap();
        let after = t0 + CODE_TTL + Duration::from_secs(1);
        assert_eq!(
            pair(&auth, &late, "Late", after).unwrap_err().code,
            Some("bad_pairing")
        );

        // Revoking a device drops the codes it registered.
        let orphan = normalize("QRSTUVWXYZ234567ABCD").unwrap();
        register(10, &orphan).unwrap();
        auth.revoke(&id).unwrap();
        assert_eq!(
            pair(&auth, &orphan, "Eve", t0).unwrap_err().code,
            Some("bad_pairing")
        );
        let e = auth
            .claim(Some(&header(&auth, &id, &k, 11, 1000, "/x", b"")), 1000)
            .unwrap_err();
        assert_eq!(e.code, Some("unpaired"), "a revoked device is refused");

        // The console code rotates every 5 minutes; the previous one works 60 s longer.
        let shown = auth.console_code();
        let rotated = t0 + CONSOLE_ROTATE;
        assert!(pair(&auth, &shown, "Scan", rotated + Duration::from_secs(59)).is_ok());
        let auth2 = Auth::open(tempfile::tempdir().unwrap().path()).unwrap();
        let shown = auth2.console_code();
        let gone = t0 + CONSOLE_ROTATE + CONSOLE_GRACE + Duration::from_secs(1);
        assert_eq!(
            pair(&auth2, &shown, "Old", gone).unwrap_err().code,
            Some("bad_pairing")
        );
    }

    /// P3: a device removed between its accepted request and the registration leaves no
    /// add-device code behind. P5: a `forget-devices` marker that cannot be removed takes
    /// effect once, not again for every device paired afterwards.
    #[test]
    fn a_removed_device_registers_no_code_and_a_stuck_marker_forgets_once() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t0 = Instant::now();
        let (id, k) = pair(&auth, &auth.console_code(), "Laptop", t0).unwrap();
        let h = header(&auth, &id, &k, 7, 1000, "/api/devices/pairing", b"");
        let by = send(&auth, &h, "/api/devices/pairing", b"", 1000).unwrap();
        auth.revoke(&id).unwrap();
        let code = normalize("ZENC2URVE5PAIR7QCODE").unwrap();
        let e = auth
            .register(&by, &hex(&wrap(&k, 7, &code)), t0)
            .unwrap_err();
        assert_eq!(e.code, Some("unpaired"));
        assert_eq!(
            pair(&auth, &code, "Eve", t0).unwrap_err().code,
            Some("bad_pairing")
        );

        // A marker `unlink` cannot remove: a directory with something in it.
        pair(&auth, &auth.console_code(), "Phone", t0).unwrap();
        let marker = dir.path().join(FORGET_MARKER);
        fs::create_dir(&marker).unwrap();
        fs::write(marker.join("x"), b"").unwrap();
        assert!(auth.take_forget_notice());
        assert!(auth.list("").is_empty());
        pair(&auth, &auth.console_code(), "Phone", t0).unwrap();
        assert!(!auth.take_forget_notice(), "it took effect again");
        assert_eq!(auth.list("").len(), 1);
    }

    /// Rotation is lazy: nobody may have looked for more than a whole period. The code
    /// shown before is then more than one rotation old and gets no grace, however soon
    /// after the last rotation boundary it is tried.
    #[test]
    fn a_code_more_than_one_rotation_old_gets_no_grace() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t0 = Instant::now();
        let shown = auth.console_code();
        let late = t0 + CONSOLE_ROTATE * 2 + Duration::from_secs(1);
        assert_eq!(
            pair(&auth, &shown, "Old", late).unwrap_err().code,
            Some("bad_pairing"),
            "inside the grace of a rotation it was not replaced by"
        );
        let current = lock(&auth.state).console.code;
        assert_ne!(current, shown);
        pair(&auth, &current, "New", late).unwrap();
    }

    #[test]
    fn the_seventeenth_device_and_an_expired_one_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t = Instant::now();
        let (mut first, mut second) = (None, None);
        for i in 0..MAX_DEVICES {
            let d = pair(&auth, &auth.console_code(), &format!("d{i}"), t).unwrap();
            if first.is_some() {
                second.get_or_insert(d);
            } else {
                first = Some(d);
            }
        }
        let e = pair(&auth, &auth.console_code(), "seventeenth", t).unwrap_err();
        assert_eq!((e.status, e.code), (409, Some("device_limit")));

        // 31 days without an accepted request.
        let (id, k) = first.unwrap();
        let path = dir.path().join(FILE);
        let mut file: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let old = UnixMillis::now().0 - KEY_IDLE_MS - 86_400_000;
        file["devices"][0]["created_at"] = serde_json::json!(old);
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        // Another one was last seen "in the future": the clock was set back since.
        let (id2, k2) = second.unwrap();
        let ahead = UnixMillis::now().0 + KEY_IDLE_MS + 86_400_000;
        file["devices"][1]["last_seen_at"] = serde_json::json!(ahead);
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let e = auth
            .claim(Some(&header(&auth, &id, &k, 1, 1000, "/x", b"")), 1000)
            .unwrap_err();
        assert_eq!(e.code, Some("unpaired"));
        assert_eq!(
            auth.list("").len(),
            MAX_DEVICES,
            "deleted before any signature was checked"
        );
        // A clock behind the last use expires nothing, and the use does not move back.
        send(
            &auth,
            &header(&auth, &id2, &k2, 1, 1000, "/x", b""),
            "/x",
            b"",
            1000,
        )
        .unwrap();
        let row = auth.list("").into_iter().find(|d| d.id == id2).unwrap();
        assert_eq!(row.last_seen_at, Some(UnixMillis(ahead)));
        // The expired device's slot is free for a new one.
        pair(&auth, &auth.console_code(), "seventeenth", t).unwrap();
        assert!(auth.list("").iter().all(|d| d.id != id));
    }

    #[test]
    fn a_broken_devices_file_never_stops_the_daemon_and_stop_still_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        fs::write(&path, b"{torn").unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        assert!(auth.problem().unwrap().contains("corrupt"));
        assert!(auth.list("").is_empty());

        let (id, k) = pair(&auth, &auth.console_code(), "Pixel 8", Instant::now()).unwrap();
        assert_eq!(auth.problem(), None, "devices are stored again");
        // The stick turns unwritable: a directory where the file goes.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let h = header(&auth, &id, &k, 5, 1000, "/api/session/stop", b"");
        let claim = auth.claim(Some(&h), 1000).unwrap();
        assert_eq!(
            auth.accept(claim, "POST", "/api/session/stop", b"", true)
                .unwrap_err()
                .status,
            500
        );
        let claim = auth.claim(Some(&h), 1000).unwrap();
        auth.accept(claim, "POST", "/api/session/stop", b"", false)
            .unwrap();
        let e = auth.claim(Some(&h), 1000).unwrap_err();
        assert_eq!(
            e.last_counter(),
            Some(5),
            "the in-memory counter still refuses a replay"
        );

        let unreadable = tempfile::tempdir().unwrap();
        fs::create_dir(unreadable.path().join(FILE)).unwrap();
        let auth = Auth::open(unreadable.path()).unwrap();
        assert!(auth.problem().unwrap().contains("cannot be read"));
    }

    #[test]
    fn names_reject_invisible_and_spoofing_characters() {
        for bad in [
            "",
            "   ",
            "a\u{202e}b",
            "zero\u{200b}width",
            "li\u{2028}ne",
            "\u{e000}",
            "\u{378}",
            "bell\u{7}",
            &"x".repeat(41),
        ] {
            assert!(valid_name(bad, 40).is_err(), "{bad:?}");
        }
        assert_eq!(
            valid_name("  Pixel 8 Pro (Ø) ", 40).unwrap(),
            "Pixel 8 Pro (Ø)"
        );
        assert_eq!(ascii_name("Pixel Ø 8"), "Pixel ? 8");
    }
}
