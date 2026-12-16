//! The console code at the machine: what the machine's own console (`zencurve-console` on
//! tty1, over the local socket) shows to pair a phone, `--simulate`'s announcement of the
//! code on stdout, and the watch that applies a `forget-devices` run at the machine.

use std::sync::Arc;

use serde::Serialize;
use zc_core::UnixMillis;

use crate::auth;
use crate::shared::Shared;
use crate::sysinfo;

/// `GET /api/console` (local socket only, docs/api.md).
#[derive(Debug, Serialize)]
pub struct Pairing {
    /// `http://<address>/#pair=<code>` (the QR); `None` without a network address.
    pub url: Option<String>,
    /// Where to type the code instead; `None` without a network address.
    pub address: Option<String>,
    /// `XXXX-XXXX-XXXX-XXXX-XXXX`.
    pub code: String,
    pub devices: Vec<PairedDevice>,
    pub max_devices: usize,
    /// `devices.json` could not be read, or every device was removed by forget-devices.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PairedDevice {
    /// Printable ASCII (the console font has little else), `?` for anything else.
    pub name: String,
    pub last_seen_at: Option<UnixMillis>,
}

fn port_suffix(shared: &Shared) -> String {
    if shared.port == 80 {
        String::new()
    } else {
        format!(":{}", shared.port)
    }
}

/// The pairing URL (first IPv4 address), the code and who is paired.
pub fn pairing(shared: &Shared) -> Pairing {
    let port = port_suffix(shared);
    // Only an address: a name (mDNS) can be answered by any host on the LAN.
    let address = sysinfo::addresses()
        .into_iter()
        .next()
        .map(|a| format!("http://{a}{port}/"));
    let code = shared.auth.console_code();
    let devices = shared.auth.devices();
    let problem = shared.auth.problem().or_else(|| {
        shared
            .auth
            .forgot_at()
            .filter(|_| devices.is_empty())
            .map(|_| "All paired devices were removed by forget-devices.".to_owned())
    });
    Pairing {
        url: address
            .as_ref()
            .map(|b| format!("{b}#pair={}", auth::code_str(&code))),
        address,
        code: auth::display(&code),
        devices: devices
            .into_iter()
            .map(|(name, last_seen_at)| PairedDevice {
                name: auth::ascii_name(&name),
                last_seen_at,
            })
            .collect(),
        max_devices: auth::MAX_DEVICES,
        problem,
    }
}

/// The last code `announce` printed.
static ANNOUNCED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// `--simulate`: the pairing URL and code on stdout, each code once.
pub fn announce(shared: &Shared) {
    let p = pairing(shared);
    {
        let mut last = crate::shared::lock(&ANNOUNCED);
        if *last == p.code {
            return;
        }
        last.clone_from(&p.code);
    }
    let url = p.url.unwrap_or_else(|| {
        format!(
            "http://127.0.0.1{}/#pair={}",
            port_suffix(shared),
            p.code.replace('-', "")
        )
    });
    println!("pairing code {}  {url}", p.code);
}

/// Once a second: a `forget-devices` run at the machine takes effect on this running
/// daemon and is logged; `--simulate` prints the console code whenever it rotates.
pub fn spawn_auth_watch(shared: Arc<Shared>) {
    let spawned = std::thread::Builder::new()
        .name("auth-watch".into())
        .spawn(move || {
            while !shared.shutdown.is_cancelled() {
                if shared.auth.take_forget_notice() {
                    shared.log_event(
                        zc_tuner::Level::Warn,
                        "Every paired device was removed (forget-devices at the machine).",
                    );
                    shared.bump();
                }
                if shared.simulate {
                    announce(&shared);
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the auth watch thread: {e}");
    }
}
