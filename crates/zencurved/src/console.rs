//! The tty1 status screen (hardware only): the pairing QR and code, where to point a
//! browser, what the tuner does and why it stopped (I8). Fits 80x25.

use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use qrcode::{Color, EcLevel, QrCode};
use zc_core::UnixMillis;

use crate::api::{self, PhaseJson, StatusJson};
use crate::auth;
use crate::shared::Shared;
use crate::sysinfo;

const TTY: &str = "/dev/tty1";
const PERIOD: Duration = Duration::from_secs(2);
const COLS: usize = 80;
const ROWS: usize = 25;
/// Light modules around the code, so phone cameras find it.
const QUIET: usize = 4;

fn phase_text(p: PhaseJson) -> String {
    match p {
        PhaseJson::Preflight => "preflight (stock check)".into(),
        PhaseJson::Searching => "searching".into(),
        PhaseJson::Validating { index, of, .. } => format!("validating {index}/{of}"),
        PhaseJson::Hunting => "crash hunt".into(),
        PhaseJson::Paused => "paused".into(),
        PhaseJson::Quarantined => "quarantined".into(),
        PhaseJson::Complete => "complete".into(),
    }
}

/// `url` as a QR code in half blocks: two module rows per text row, light modules drawn
/// (a light field on the console's dark background, dark modules left blank).
pub fn qr(url: &str) -> Vec<String> {
    let Ok(code) = QrCode::with_error_correction_level(url, EcLevel::L) else {
        return Vec::new();
    };
    let w = code.width();
    let colors = code.to_colors();
    let n = w + 2 * QUIET;
    let light = |x: usize, y: usize| -> bool {
        if y >= n {
            return false;
        }
        let inside = (QUIET..QUIET + w).contains(&x) && (QUIET..QUIET + w).contains(&y);
        !inside || colors.get((y - QUIET) * w + (x - QUIET)) == Some(&Color::Light)
    };
    (0..n)
        .step_by(2)
        .map(|y| {
            (0..n)
                .map(|x| match (light(x, y), light(x, y + 1)) {
                    (true, true) => '\u{2588}',
                    (true, false) => '\u{2580}',
                    (false, true) => '\u{2584}',
                    (false, false) => ' ',
                })
                .collect()
        })
        .collect()
}

/// Up to `max` lines of at most `width` characters (words kept whole where possible; the
/// last line ends in "..." when text was cut).
fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let need = cur.chars().count() + usize::from(!cur.is_empty()) + word.chars().count();
        if need > width && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
        while cur.chars().count() > width {
            let head: String = cur.chars().take(width).collect();
            let rest: String = cur.chars().skip(width).collect();
            lines.push(head);
            cur = rest;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(last) = lines.last_mut() {
            let keep: String = last.chars().take(width.saturating_sub(3)).collect();
            *last = format!("{keep}...");
        }
    }
    lines
}

fn fit(s: &str, width: usize) -> String {
    let mut out: String = s.chars().take(width).collect();
    let pad = width.saturating_sub(out.chars().count());
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

/// What the screen shows besides the status.
pub struct Pairing {
    /// `http://<address>/#pair=<code>` (the QR); `None` without a network address.
    pub url: Option<String>,
    /// Where to type the code instead.
    pub base: String,
    pub code: String,
    /// (name, last seen) of every paired device.
    pub devices: Vec<(String, Option<UnixMillis>)>,
    /// `devices.json` could not be read.
    pub problem: Option<String>,
}

fn ago(at: Option<UnixMillis>, now: UnixMillis) -> String {
    let Some(at) = at else {
        return "never".into();
    };
    let min = now.0.saturating_sub(at.0) / 60_000;
    match min {
        0 => "now".into(),
        1..=59 => format!("{min} min"),
        60..=2879 => format!("{} h", min / 60),
        _ => format!("{} d", min / 1440),
    }
}

/// The whole screen: at most 25 lines of at most 80 columns. QR on the left, pairing and
/// state on the right; below, the paired devices and the cores.
pub fn render(s: &StatusJson, p: &Pairing) -> String {
    let qr = p.url.as_deref().map(qr).unwrap_or_default();
    let qr_w = qr.first().map_or(0, |l| l.chars().count());
    let right_w = COLS.saturating_sub(qr_w + 2);
    let mut right: Vec<String> = vec![
        format!("zencurve {}", s.daemon.version),
        String::new(),
        "Pair a phone: scan the code, or open".into(),
        format!("{} and type", p.base),
        format!("  {}", p.code),
        String::new(),
        format!("State:   {}", s.daemon.state),
    ];
    if let Some(r) = &s.daemon.reason {
        right.extend(wrap(&format!("Reason:  {r}"), right_w, 3));
    }
    match &s.session {
        Some(sess) => {
            right.push(format!(
                "Session: #{} {} ({})",
                sess.id,
                sess.phase
                    .map_or_else(|| "cannot be loaded here".into(), phase_text),
                sess.status
            ));
            let reason = sess.reason.as_ref().or(sess.status_reason.as_ref());
            if let Some(r) = reason.filter(|r| Some(*r) != s.daemon.reason.as_ref()) {
                right.extend(wrap(r, right_w, 2));
            }
        }
        None => right.push("Session: none (start one from the web UI)".into()),
    }
    if let Some(t) = &s.test {
        right.extend(wrap(
            &format!(
                "Test: {} ({:.0}/{:.0} s)",
                t.label, t.elapsed_s, t.duration_s
            ),
            right_w,
            2,
        ));
    }
    if let Some(w) = &s.wait {
        right.extend(wrap(&format!("Waiting: {}", w.reason), right_w, 1));
    }
    right.push(format!(
        "Tctl {}  Package {}",
        s.telemetry
            .sensors
            .tctl_c
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.1} C")),
        s.telemetry
            .sensors
            .package_w
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.0} W"))
    ));

    // Beside the QR there is room for its rows only (the right column fits them).
    let top = if qr.is_empty() { right.len() } else { qr.len() };
    let mut lines: Vec<String> = (0..top)
        .map(|i| {
            let left = qr.get(i).map_or_else(|| " ".repeat(qr_w), Clone::clone);
            let r = right.get(i).map_or("", String::as_str);
            format!("{left}  {}", fit(r, right_w)).trim_end().to_owned()
        })
        .collect();

    // Below: who is paired (names as printable ASCII), then the cores, six to a line.
    let paired = match &p.problem {
        Some(problem) => format!("Paired devices: none ({problem})"),
        None if p.devices.is_empty() => "Paired devices: none".to_owned(),
        None => {
            let now = UnixMillis::now();
            let list: Vec<String> = p
                .devices
                .iter()
                .map(|(name, seen)| {
                    let name: String = auth::ascii_name(name).chars().take(16).collect();
                    format!("{name} ({})", ago(*seen, now))
                })
                .collect();
            format!(
                "Paired devices ({} of {}, last seen): {}",
                p.devices.len(),
                auth::MAX_DEVICES,
                list.join(", ")
            )
        }
    };
    let reserve = if s.cores.is_empty() { 0 } else { 2 };
    let room = ROWS.saturating_sub(lines.len() + reserve).clamp(1, 2);
    lines.extend(wrap(&paired, COLS, room));
    if !s.cores.is_empty() && lines.len() + 2 <= ROWS {
        lines.push("Cores (current/best; * under test, x excluded):".into());
        let cells: Vec<String> = s
            .cores
            .iter()
            .map(|c| {
                let mark = if c.phase == zc_tuner::Phase::Excluded {
                    'x'
                } else if c.in_test {
                    '*'
                } else {
                    ' '
                };
                let best = c.best.map_or_else(|| "-".to_owned(), |b| b.to_string());
                fit(&format!("{:>2}{mark}{:>4}/{best}", c.core.0, c.current), 13)
            })
            .collect();
        let room = ROWS - lines.len();
        let rows: Vec<&[String]> = cells.chunks(6).collect();
        let shown = rows.len().min(room);
        for (i, row) in rows.iter().take(shown).enumerate() {
            let mut line = row.concat();
            if i + 1 == shown && shown < rows.len() {
                line = format!(
                    "{}+{} more in the web UI",
                    row[..row.len().saturating_sub(2)].concat(),
                    cells.len() - (i * 6 + row.len().saturating_sub(2))
                );
            }
            lines.push(line.trim_end().to_owned());
        }
    }
    lines.truncate(ROWS);
    lines.join("\n")
}

fn port_suffix(shared: &Shared) -> String {
    if shared.port == 80 {
        String::new()
    } else {
        format!(":{}", shared.port)
    }
}

/// The pairing URL (first IPv4 address).
pub fn pairing(shared: &Shared) -> Pairing {
    let port = port_suffix(shared);
    // Only an address: a name (mDNS) can be answered by any host on the LAN.
    let base = sysinfo::addresses()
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
            .map(|_| "all removed by forget-devices".to_owned())
    });
    Pairing {
        url: base
            .as_ref()
            .map(|b| format!("{b}#pair={}", auth::code_str(&code))),
        base: base.unwrap_or_else(|| "(no network address yet)".into()),
        code: auth::display(&code),
        devices,
        problem,
    }
}

/// The last code `announce` printed.
static ANNOUNCED: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// `--simulate`: the pairing URL and code on stdout (there is no tty1 screen), each code
/// once.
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

pub fn spawn(shared: Arc<Shared>) {
    let spawned = std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            let mut warned = false;
            while !shared.shutdown.is_cancelled() {
                let screen = render(&api::status(&shared), &pairing(&shared));
                let written = std::fs::OpenOptions::new()
                    .write(true)
                    .open(TTY)
                    .and_then(|mut tty| tty.write_all(format!("\x1b[H\x1b[2J{screen}").as_bytes()));
                if let Err(e) = written
                    && !warned
                {
                    tracing::warn!("console {TTY}: {e}");
                    warned = true;
                }
                std::thread::sleep(PERIOD);
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the console thread: {e}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use zc_core::CoreId;

    use super::*;
    use crate::api::{CoreJson, DaemonJson, SessionJson, WaitJson};

    /// The tty is 80x25: a longer screen scrolls the QR code off the top, a wider line
    /// wraps into it. Worst case: the longest IPv4 address (port 80), 16 cores, 16
    /// devices with long and non-ASCII names, long reasons.
    #[test]
    fn the_screen_fits_80_by_25_with_the_whole_qr_code() {
        let long = "The machine crashed three times during validation stage 4 and the culprit could not be attributed to one core.";
        let cores = (0..16)
            .map(|i| CoreJson {
                core: CoreId(i),
                phase: zc_tuner::Phase::Hardened,
                current: -45,
                best: Some(-44),
                baseline: 0,
                provisional: true,
                in_test: i == 3,
                crash_count: 0,
                thermal_aborts: 0,
                tested_s: 0.0,
                hardening_tier: None,
                perf: None,
            })
            .collect();
        let s = StatusJson {
            at: UnixMillis(0),
            ui_build: "",
            daemon: DaemonJson {
                state: "paused",
                reason: Some(long.into()),
                since_at: UnixMillis(0),
                version: "0.1.0",
                simulate: false,
            },
            session: Some(SessionJson {
                id: 12,
                created_at: UnixMillis(0),
                status: "paused",
                status_reason: Some(format!("{long} (session)")),
                phase: Some(PhaseJson::Validating {
                    stage: 4,
                    of: 7,
                    index: 4,
                }),
                reason: None,
                validation_dirty: false,
                poweroff_when_done: false,
                max_offset: None,
                direction: None,
                bench: None,
            }),
            test: None,
            wait: Some(WaitJson {
                reason: long.into(),
                until_at: UnixMillis(0),
            }),
            cores,
            telemetry: crate::api::TelemetryJson::default(),
            tools: Vec::new(),
            supervisor: crate::shared::SupervisorView::default(),
            watchdog: crate::sysinfo::WatchdogDevice::default(),
            machine: crate::api::MachineJson {
                id: Some(1),
                undecided: false,
                stock_check: None,
            },
            clock: crate::auth::Clock {
                epoch: "9f3a1c20".into(),
                ms: 0,
            },
        };
        let p = Pairing {
            url: Some("http://255.255.255.255/#pair=ABCDEFGHIJKLMNOPQRST".into()),
            base: "http://255.255.255.255/".into(),
            code: "ABCD-EFGH-IJKL-MNOP-QRST".into(),
            devices: (0..16)
                .map(|i| {
                    (
                        format!("Pixel 8 Pro Ü \u{1F600} phone {i:02}"),
                        Some(UnixMillis(0)),
                    )
                })
                .collect(),
            problem: None,
        };
        let screen = render(&s, &p);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines.len() <= ROWS, "{} lines:\n{screen}", lines.len());
        for l in &lines {
            assert!(l.chars().count() <= COLS, "too wide: {l}");
            assert!(
                l.chars().all(|c| c.is_ascii_graphic()
                    || c == ' '
                    || ('\u{2580}'..='\u{2588}').contains(&c)),
                "not drawable on tty1: {l}"
            );
        }
        let qr = qr(p.url.as_deref().unwrap());
        assert!(!qr.is_empty(), "the pairing URL does not fit a QR code");
        for (i, row) in qr.iter().enumerate() {
            assert!(lines[i].starts_with(row.as_str()), "QR row {i} is cut");
        }
        assert!(screen.contains("ABCD-EFGH-IJKL-MNOP-QRST"));
        assert!(
            screen.contains("Pixel 8 Pro ? ?"),
            "devices listed:\n{screen}"
        );
        assert!(
            screen.contains("15  -45/-44"),
            "the last core is shown:\n{screen}"
        );
    }
}
