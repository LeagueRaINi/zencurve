//! Device pairing and signed requests (docs/api.md, Auth). Nothing secret crosses the
//! network: the pairing code reaches the browser optically, both sides derive the device
//! key, every state change carries an HMAC over method, target, counter and body.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zc_core::UnixMillis;

use crate::shared::{ApiError, lock};

pub const MAX_DEVICES: usize = 16;
const MAX_PENDING_CODES: usize = 4;
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
const PAIR_ATTEMPTS_PER_MINUTE: usize = 10;
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const MAX_COUNTER: u64 = (1 << 53) - 1;
const FILE: &str = "devices.json";

/// A pairing code's secret: its 16 normalized ASCII characters.
pub type Code = [u8; 16];
pub type Key = [u8; 32];

// ---------------------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------------------

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lowercase-or-uppercase hex of exactly `N` bytes.
pub fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.as_bytes();
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, pair) in s.chunks(2).enumerate() {
        let digit = |c: u8| (c as char).to_digit(16);
        let v = digit(pair[0])? * 16 + digit(pair[1])?;
        out[i] = u8::try_from(v).ok()?;
    }
    Some(out)
}

pub fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut b = [0u8; N];
    fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

/// Constant-time equality (no early exit on the first difference).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for (i, x) in a.iter().enumerate() {
        diff |= x ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> Key {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key)
        .unwrap_or_else(|_| unreachable!("HMAC takes keys of any length"));
    for p in parts {
        mac.update(p);
    }
    mac.finalize().into_bytes().into()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Uppercase, `-` and whitespace removed; 16 characters of the base32 alphabet (what the
/// UI does with a typed code).
#[cfg(test)]
pub fn normalize(input: &str) -> Option<Code> {
    let chars: Vec<u8> = input
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .map(|c| u8::try_from(c).unwrap_or(0))
        .collect();
    let code: Code = chars.try_into().ok()?;
    code.iter().all(|b| ALPHABET.contains(b)).then_some(code)
}

/// `XXXX-XXXX-XXXX-XXXX`.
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
    let raw: [u8; 16] = random()?;
    Ok(raw.map(|b| ALPHABET[usize::from(b & 31)]))
}

pub fn pairing_id(s: &Code) -> String {
    let digest = sha256_hex(&[b"zc-pair-id-v1\n".as_slice(), s].concat());
    digest[..16].to_owned()
}

pub fn pair_mac(s: &Code, pairing_id: &str, client_nonce: &str, name: &str) -> Key {
    hmac(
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

pub fn request_sig(k: &Key, method: &str, target: &str, counter: u64, body: &[u8]) -> Key {
    hmac(
        k,
        &[
            b"zc1\n",
            method.as_bytes(),
            b"\n",
            target.as_bytes(),
            b"\n",
            counter.to_string().as_bytes(),
            b"\n",
            sha256_hex(body).as_bytes(),
        ],
    )
}

/// The XOR pad of an add-device code sent with `counter` (its own inverse).
pub fn wrap(k: &Key, counter: u64, code: &[u8; 16]) -> [u8; 16] {
    let pad = hmac(k, &[b"zc-wrap-v1\n", counter.to_string().as_bytes()]);
    let mut out = *code;
    for (o, p) in out.iter_mut().zip(pad) {
        *o ^= p;
    }
    out
}

// ---------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    name: String,
    /// Hex of the 32-byte device key.
    key: String,
    created_at: UnixMillis,
    last_seen_at: Option<UnixMillis>,
    last_counter: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DevicesFile {
    devices: Vec<Device>,
}

#[derive(Debug, Clone)]
struct Pending {
    code: Code,
    pairing_id: String,
    /// `None`: the console code (replaced at start and when used).
    expires: Option<(Instant, UnixMillis)>,
}

impl Pending {
    fn new(code: Code, expires: Option<(Instant, UnixMillis)>) -> Self {
        Self {
            pairing_id: pairing_id(&code),
            code,
            expires,
        }
    }
}

#[derive(Debug)]
struct State {
    devices: Vec<Device>,
    console: Pending,
    added: Vec<Pending>,
    attempts: VecDeque<Instant>,
}

/// Paired devices (persisted) and pairing codes (in memory).
#[derive(Debug)]
pub struct Auth {
    path: PathBuf,
    state: Mutex<State>,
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
    #[serde(skip)]
    pub name: String,
}

/// The parsed `Authorization: ZC1` header of a known device whose counter is fresh.
#[derive(Debug, Clone)]
pub struct Claim {
    device_id: String,
    counter: u64,
    key: Key,
}

/// An accepted signed request.
#[derive(Debug, Clone)]
pub struct Signed {
    pub device_id: String,
    pub name: String,
    pub counter: u64,
    key: Key,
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

/// 1-40 characters after trimming, no control characters.
pub fn valid_name(name: &str) -> Result<String, ApiError> {
    let n = name.trim();
    let len = n.chars().count();
    if !(1..=40).contains(&len) || n.chars().any(char::is_control) {
        return Err(ApiError::new(
            400,
            "name must be 1-40 characters without control characters",
        ));
    }
    Ok(n.to_owned())
}

/// Replaces `path` atomically and durably: temp file (0600) + fsync + rename + fsync dir.
fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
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

impl Auth {
    /// Loads `<dir>/devices.json` (a corrupt file is set aside, not trusted) and draws the
    /// console code.
    pub fn open(dir: &Path) -> std::io::Result<Auth> {
        let path = dir.join(FILE);
        let devices = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<DevicesFile>(&bytes) {
                Ok(f) => f.devices,
                Err(e) => {
                    tracing::error!(
                        "{}: {e}; set aside, every device must pair again",
                        path.display()
                    );
                    fs::rename(&path, path.with_extension("json.corrupt"))?;
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Auth {
            path,
            state: Mutex::new(State {
                devices,
                console: Pending::new(new_code()?, None),
                added: Vec::new(),
                attempts: VecDeque::new(),
            }),
        })
    }

    /// The console's pairing code.
    pub fn console_code(&self) -> Code {
        lock(&self.state).console.code
    }

    pub fn device_count(&self) -> usize {
        lock(&self.state).devices.len()
    }

    fn persist(&self, devices: &[Device]) -> Result<(), ApiError> {
        let bytes = serde_json::to_vec(&DevicesFile {
            devices: devices.to_vec(),
        })
        .map_err(|e| ApiError::new(500, e.to_string()))?;
        write_durably(&self.path, &bytes)
            .map_err(|e| ApiError::new(500, format!("{}: {e}", self.path.display())))
    }

    /// `POST /api/pair`.
    pub fn pair(&self, req: &PairRequest, now: Instant) -> Result<Paired, ApiError> {
        let mut st = lock(&self.state);
        // 10 attempts per minute, all clients together.
        while st
            .attempts
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            st.attempts.pop_front();
        }
        if st.attempts.len() >= PAIR_ATTEMPTS_PER_MINUTE {
            let wait = st.attempts.front().map_or(60, |t| {
                60u64.saturating_sub(now.duration_since(*t).as_secs())
            });
            return Err(ApiError::new(429, "too many pairing attempts")
                .with_code("rate_limited")
                .with_retry_after(wait.max(1)));
        }
        st.attempts.push_back(now);
        st.added
            .retain(|p| p.expires.is_some_and(|(at, _)| at > now));

        let name = valid_name(&req.name)?;
        let client_nonce = req.client_nonce.to_ascii_lowercase();
        if unhex::<16>(&client_nonce).is_none() {
            return Err(ApiError::new(400, "client_nonce must be 32 hex characters"));
        }
        let mac = unhex::<32>(&req.mac).ok_or_else(bad_pairing)?;
        // Every pending code is checked (no early exit on the id): same answer for an
        // unknown, used or expired code and a wrong mac.
        let candidates = std::iter::once((None, &st.console))
            .chain(st.added.iter().enumerate().map(|(i, p)| (Some(i), p)));
        let mut matched = None;
        for (slot, p) in candidates {
            let id_ok = ct_eq(p.pairing_id.as_bytes(), req.pairing_id.as_bytes());
            let mac_ok = ct_eq(
                &pair_mac(&p.code, &p.pairing_id, &client_nonce, &req.name),
                &mac,
            );
            if id_ok && mac_ok {
                matched = Some((slot, p.code));
            }
        }
        let Some((slot, code)) = matched else {
            return Err(bad_pairing());
        };
        if st.devices.len() >= MAX_DEVICES {
            return Err(
                ApiError::new(409, "16 devices are paired: remove one first")
                    .with_code("device_limit"),
            );
        }
        let device_id = hex(&random::<8>().map_err(|e| ApiError::new(500, e.to_string()))?);
        let server_nonce = hex(&random::<16>().map_err(|e| ApiError::new(500, e.to_string()))?);
        let key = device_key(&code, &client_nonce, &server_nonce);
        let mut devices = st.devices.clone();
        devices.push(Device {
            id: device_id.clone(),
            name: name.clone(),
            key: hex(&key),
            created_at: UnixMillis::now(),
            last_seen_at: None,
            last_counter: 0,
        });
        self.persist(&devices)?;
        st.devices = devices;
        // Single use.
        match slot {
            None => {
                st.console = Pending::new(
                    new_code().map_err(|e| ApiError::new(500, e.to_string()))?,
                    None,
                );
            }
            Some(i) => {
                st.added.remove(i);
            }
        }
        Ok(Paired {
            confirm: hex(&confirm(&key, &device_id)),
            device_id,
            server_nonce,
            name,
        })
    }

    /// Steps 1 and 2 of a signed request, before any body is read.
    pub fn claim(&self, header: Option<&str>) -> Result<Claim, ApiError> {
        let rest = header
            .and_then(|h| h.trim().strip_prefix("ZC1 "))
            .ok_or_else(unpaired)?;
        let mut parts = rest.trim().split(':');
        let (Some(id), Some(counter), Some(sig), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(unpaired());
        };
        let counter: u64 = counter
            .parse()
            .ok()
            .filter(|c| (1..=MAX_COUNTER).contains(c) && !counter.starts_with('0'))
            .ok_or_else(unpaired)?;
        if unhex::<32>(sig).is_none() {
            return Err(unpaired());
        }
        let st = lock(&self.state);
        let device = st
            .devices
            .iter()
            .find(|d| ct_eq(d.id.as_bytes(), id.as_bytes()))
            .ok_or_else(unpaired)?;
        if counter <= device.last_counter {
            return Err(ApiError::new(401, "request counter already used")
                .with_code("stale_counter")
                .with_last_counter(device.last_counter));
        }
        Ok(Claim {
            device_id: device.id.clone(),
            counter,
            key: unhex::<32>(&device.key).ok_or_else(unpaired)?,
        })
    }

    /// Steps 3 and 4: the signature over the body, then the counter on disk before the
    /// request may act. A failed check never moves the counter.
    pub fn accept(
        &self,
        claim: Claim,
        header: Option<&str>,
        method: &str,
        target: &str,
        body: &[u8],
    ) -> Result<Signed, ApiError> {
        let sig = header
            .and_then(|h| h.trim().rsplit(':').next())
            .and_then(|s| unhex::<32>(s.trim()))
            .ok_or_else(unpaired)?;
        let want = request_sig(&claim.key, method, target, claim.counter, body);
        if !ct_eq(&want, &sig) {
            return Err(ApiError::new(401, "bad request signature").with_code("bad_signature"));
        }
        let mut st = lock(&self.state);
        // Re-checked under the lock: a concurrent request of the same device may have won.
        let Some(i) = st.devices.iter().position(|d| d.id == claim.device_id) else {
            return Err(unpaired());
        };
        if claim.counter <= st.devices[i].last_counter {
            return Err(ApiError::new(401, "request counter already used")
                .with_code("stale_counter")
                .with_last_counter(st.devices[i].last_counter));
        }
        let mut devices = st.devices.clone();
        devices[i].last_counter = claim.counter;
        devices[i].last_seen_at = Some(UnixMillis::now());
        self.persist(&devices)?;
        st.devices = devices;
        Ok(Signed {
            device_id: claim.device_id,
            name: st.devices[i].name.clone(),
            counter: claim.counter,
            key: claim.key,
        })
    }

    pub fn list(&self, current: &str) -> Vec<DeviceRow> {
        lock(&self.state)
            .devices
            .iter()
            .map(|d| DeviceRow {
                id: d.id.clone(),
                name: d.name.clone(),
                created_at: d.created_at,
                last_seen_at: d.last_seen_at,
                current: d.id == current,
            })
            .collect()
    }

    pub fn rename(&self, id: &str, name: &str, current: &str) -> Result<DeviceRow, ApiError> {
        let name = valid_name(name)?;
        let mut st = lock(&self.state);
        let i = st
            .devices
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| ApiError::new(404, format!("no device {id}")))?;
        let mut devices = st.devices.clone();
        devices[i].name = name;
        self.persist(&devices)?;
        st.devices = devices;
        let d = &st.devices[i];
        Ok(DeviceRow {
            id: d.id.clone(),
            name: d.name.clone(),
            created_at: d.created_at,
            last_seen_at: d.last_seen_at,
            current: d.id == current,
        })
    }

    /// Revokes `id`; returns its name.
    pub fn revoke(&self, id: &str) -> Result<String, ApiError> {
        let mut st = lock(&self.state);
        let i = st
            .devices
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| ApiError::new(404, format!("no device {id}")))?;
        let mut devices = st.devices.clone();
        let gone = devices.remove(i);
        self.persist(&devices)?;
        st.devices = devices;
        Ok(gone.name)
    }

    /// `POST /api/devices/pairing`: an add-device code wrapped with the sender's key.
    /// Returns its pairing id and expiry.
    pub fn register(
        &self,
        by: &Signed,
        wrapped: &str,
        now: Instant,
    ) -> Result<(String, UnixMillis), ApiError> {
        let wrapped = unhex::<16>(wrapped)
            .ok_or_else(|| ApiError::new(400, "wrapped must be 32 hex characters"))?;
        let code = wrap(&by.key, by.counter, &wrapped);
        if !code.iter().all(|b| ALPHABET.contains(b)) {
            return Err(ApiError::new(
                400,
                "the unwrapped bytes are not a pairing code",
            ));
        }
        let mut st = lock(&self.state);
        st.added
            .retain(|p| p.expires.is_some_and(|(at, _)| at > now));
        if st.added.len() >= MAX_PENDING_CODES {
            return Err(ApiError::new(409, "4 pairing codes are already pending")
                .with_code("too_many_codes"));
        }
        let ms = u64::try_from(CODE_TTL.as_millis()).unwrap_or(u64::MAX);
        let expires_at = UnixMillis(UnixMillis::now().0.saturating_add(ms));
        let p = Pending::new(code, Some((now + CODE_TTL, expires_at)));
        let id = p.pairing_id.clone();
        st.added.push(p);
        Ok((id, expires_at))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CODE: &str = "K7QF-2M5X-PD4T-HW3A";
    const CLIENT_NONCE: &str = "000102030405060708090a0b0c0d0e0f";
    const SERVER_NONCE: &str = "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff";
    const KEY: &str = "415c3ff6b9130981fc7f300f6ed0d73db9e4b8002c3e15830e07a5a0bbac8f64";

    /// Every value of the docs/api.md test vector table.
    #[test]
    fn the_contract_test_vectors_hold() {
        let s = normalize(CODE).unwrap();
        assert_eq!(normalize(" k7qf 2m5x-pd4t-hw3a "), Some(s));
        let id = pairing_id(&s);
        assert_eq!(id, "5e8bf8b78833d93a");
        assert_eq!(
            hex(&pair_mac(&s, &id, CLIENT_NONCE, "Pixel 8")),
            "30782dbea6e36efc2bce35385f80e445aa19813637721b1a32821d2d00ac02b4"
        );
        let k = device_key(&s, CLIENT_NONCE, SERVER_NONCE);
        assert_eq!(hex(&k), KEY);
        assert_eq!(
            hex(&confirm(&k, "0123456789abcdef")),
            "0a0c5f8ddf019dfe0aca1f1a03a8e1f0a2ed5636efbd7b7da0e2ec406020c1ca"
        );
        assert_eq!(
            hex(&request_sig(
                &k,
                "POST",
                "/api/session/pause",
                1_765_750_142_500,
                b"{}"
            )),
            "1d399605642f134269d0ac56b20fd07e73c063b8db617ff0d328d3f34d5f8f3f"
        );
        assert_eq!(
            hex(&request_sig(
                &k,
                "GET",
                "/api/devices",
                1_765_750_142_501,
                b""
            )),
            "e9b65b6b0bb41bf8756428343f6158fde758df68fe26eeab8183e43c20ee98e8"
        );
        let new = normalize("ZENC2URVE5PAIR7Q").unwrap();
        let wrapped = wrap(&k, 1_765_750_142_502, &new);
        assert_eq!(hex(&wrapped), "7afb966d64ea837e0c89319869140ba3");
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
                1_765_750_142_502,
                br#"{"wrapped":"7afb966d64ea837e0c89319869140ba3"}"#
            )),
            "fd892f4ab53bf8e3f5eeffaf16d7cdcd44eb6776e3452e6ea8bcee90ea3fff2a"
        );
        assert_eq!(pairing_id(&new), "dba6c23e32aad35e");
    }

    /// A client that pairs with `code` (as the UI does); returns (device id, key).
    fn pair(auth: &Auth, code: &Code, name: &str, now: Instant) -> Result<(String, Key), ApiError> {
        let id = pairing_id(code);
        let nonce = hex(&random::<16>().unwrap());
        let req = PairRequest {
            pairing_id: id.clone(),
            client_nonce: nonce.clone(),
            name: name.into(),
            mac: hex(&pair_mac(code, &id, &nonce, name)),
        };
        let p = auth.pair(&req, now)?;
        let k = device_key(code, &nonce, &p.server_nonce);
        assert_eq!(p.confirm, hex(&confirm(&k, &p.device_id)));
        Ok((p.device_id, k))
    }

    fn header(id: &str, k: &Key, counter: u64, method: &str, target: &str, body: &[u8]) -> String {
        format!(
            "ZC1 {id}:{counter}:{}",
            hex(&request_sig(k, method, target, counter, body))
        )
    }

    fn send(
        auth: &Auth,
        h: &str,
        method: &str,
        target: &str,
        body: &[u8],
    ) -> Result<Signed, ApiError> {
        let claim = auth.claim(Some(h))?;
        auth.accept(claim, Some(h), method, target, body)
    }

    fn code_of(e: &ApiError) -> Option<&'static str> {
        e.code
    }

    #[test]
    fn pairing_and_signed_requests_refuse_every_replay_and_forgery() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let t0 = Instant::now();
        let console = auth.console_code();
        let (id, k) = pair(&auth, &console, "Pixel 8", t0).unwrap();
        // The console code is single use and replaced.
        assert_eq!(
            code_of(&pair(&auth, &console, "again", t0).unwrap_err()),
            Some("bad_pairing")
        );
        assert_ne!(auth.console_code(), console);

        let h = header(&id, &k, 5, "POST", "/api/session/pause", b"{}");
        assert_eq!(
            send(&auth, &h, "POST", "/api/session/pause", b"{}")
                .unwrap()
                .name,
            "Pixel 8"
        );
        // Replayed counter refused.
        let e = send(&auth, &h, "POST", "/api/session/pause", b"{}").unwrap_err();
        assert_eq!((e.code, e.last_counter), (Some("stale_counter"), Some(5)));
        // A bad signature does not move the counter: 6 still works afterwards.
        let forged = header(&id, &k, 6, "POST", "/api/session/stop", b"{}");
        assert_eq!(
            code_of(&send(&auth, &forged, "POST", "/api/session/pause", b"{}").unwrap_err()),
            Some("bad_signature")
        );
        let h6 = header(&id, &k, 6, "GET", "/api/devices", b"");
        send(&auth, &h6, "GET", "/api/devices", b"").unwrap();
        // The counter survives a restart (durable before acting).
        let auth = Auth::open(dir.path()).unwrap();
        let e = send(&auth, &h6, "GET", "/api/devices", b"").unwrap_err();
        assert_eq!(e.last_counter, Some(6));

        // Add-device code: wrapped round trip, single use, expiry.
        let h7 = header(&id, &k, 7, "POST", "/api/devices/pairing", b"");
        let by = send(&auth, &h7, "POST", "/api/devices/pairing", b"").unwrap();
        let new = normalize("ZENC2URVE5PAIR7Q").unwrap();
        let (pid, _) = auth.register(&by, &hex(&wrap(&k, 7, &new)), t0).unwrap();
        assert_eq!(pid, pairing_id(&new));
        let (id2, _) = pair(&auth, &new, "Laptop", t0).unwrap();
        assert_eq!(
            code_of(&pair(&auth, &new, "Laptop", t0).unwrap_err()),
            Some("bad_pairing")
        );
        let h8 = header(&id, &k, 8, "POST", "/api/devices/pairing", b"");
        let by = send(&auth, &h8, "POST", "/api/devices/pairing", b"").unwrap();
        let other = normalize("ABCDEFGHIJKLMNOP").unwrap();
        auth.register(&by, &hex(&wrap(&k, 8, &other)), t0).unwrap();
        let late = t0 + CODE_TTL + Duration::from_secs(1);
        assert_eq!(
            code_of(&pair(&auth, &other, "Late", late).unwrap_err()),
            Some("bad_pairing")
        );

        // Revoked device refused.
        auth.revoke(&id2).unwrap();
        let e = auth
            .claim(Some(&format!("ZC1 {id2}:9:{}", "0".repeat(64))))
            .unwrap_err();
        assert_eq!(e.code, Some("unpaired"));
    }

    #[test]
    fn the_seventeenth_device_and_the_eleventh_attempt_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let mut t = Instant::now();
        for i in 0..MAX_DEVICES {
            // One minute apart: the rate limit is not what is tested here.
            t += Duration::from_secs(60);
            pair(&auth, &auth.console_code(), &format!("d{i}"), t).unwrap();
        }
        t += Duration::from_secs(60);
        let e = pair(&auth, &auth.console_code(), "seventeenth", t).unwrap_err();
        assert_eq!((e.status, e.code), (409, Some("device_limit")));

        let dir = tempfile::tempdir().unwrap();
        let auth = Auth::open(dir.path()).unwrap();
        let wrong = normalize("AAAAAAAAAAAAAAAA").unwrap();
        for _ in 0..PAIR_ATTEMPTS_PER_MINUTE {
            assert_eq!(
                code_of(&pair(&auth, &wrong, "x", t).unwrap_err()),
                Some("bad_pairing")
            );
        }
        let e = pair(&auth, &auth.console_code(), "right code, too late", t).unwrap_err();
        assert_eq!((e.status, e.code), (429, Some("rate_limited")));
        assert_eq!(e.retry_after, Some(60));
        pair(
            &auth,
            &auth.console_code(),
            "a minute later",
            t + Duration::from_secs(60),
        )
        .unwrap();
    }
}
