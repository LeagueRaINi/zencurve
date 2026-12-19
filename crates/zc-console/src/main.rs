//! zencurve-console: the tuned PC's own console. A keyboard UI on tty1 that talks to
//! zencurved only through its HTTP API, over the daemon's local socket: status, session
//! control, test runs, results and the log without a phone (DESIGN.md, Console).
//!
//! ```text
//! zencurve-console                      /run/zencurve/local.sock (the image's service)
//! zencurve-console --socket PATH        another daemon's socket (zencurved --simulate DIR:
//!                                       DIR/run/local.sock)
//! zencurve-console --url http://H:P/    over TCP, for development: reads only
//! ```

mod app;
mod client;
mod glyph;
mod model;
mod qr;
mod ui;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::app::{Action, App, Key, Tab};
use crate::client::{Client, Fail, Target};
use crate::model::{
    Checks, ConfigPage, Events, Pairing, Results, Status, System, TelemetryPage, TelemetryRow,
};

const DEFAULT_SOCKET: &str = "/run/zencurve/local.sock";
const USAGE: &str = "\
usage: zencurve-console [--socket PATH]   the daemon's local socket (default /run/zencurve/local.sock;
                                          zencurved --simulate DIR has it in DIR/run/local.sock)
       zencurve-console --url http://HOST:PORT/   over TCP, for development (reads only: controls
                                          there need a paired device)";

/// The web theme's colours for the Linux console's 16 palette slots (`ui::Theme::linux`
/// uses 0 background, 1 danger, 2 accent, 3 warning, 4 selection, 5 graph hatching,
/// 6 graph fill (a dark accent), 7 secondary text, 8 faint text, 15 text; the rest repeat
/// them).
const PALETTE: [&str; 16] = [
    "0b0c0f", "f2625f", "4bdcbf", "e9b44c", "232730", "3a3f4a", "1a4a41", "aeb2ba", "878c96",
    "f2625f", "4bdcbf", "e9b44c", "232730", "878c96", "4bdcbf", "f0f1f4",
];

fn parse_args(args: &[String]) -> Result<Target, String> {
    match args {
        [] => Ok(Target::Socket(PathBuf::from(DEFAULT_SOCKET))),
        [flag, path] if flag == "--socket" => Ok(Target::Socket(PathBuf::from(path))),
        [flag, url] if flag == "--url" => {
            let rest = url
                .strip_prefix("http://")
                .ok_or_else(|| format!("{url}: only http:// URLs"))?;
            let host = rest.split('/').next().unwrap_or_default();
            if host.is_empty() {
                return Err(format!("{url}: no host"));
            }
            Ok(Target::Tcp(if host.contains(':') {
                host.to_owned()
            } else {
                format!("{host}:80")
            }))
        }
        _ => Err("unknown arguments".into()),
    }
}

/// What the poller brings in.
#[derive(Debug)]
enum Update {
    Status(Result<Box<Status>, Fail>),
    Pairing(Option<Pairing>),
    Telemetry(Vec<TelemetryRow>),
    Results(Result<Results, Fail>),
    Events(Events),
    Checks(Result<Checks, Fail>),
    System(System),
    Config(ConfigPage),
    Answer(Action, Result<(), Fail>),
}

/// Reads what the visible screen needs, each at its own pace; a kick reads everything now.
fn poll(client: &Client, tab: &AtomicUsize, kick: &Receiver<()>, tx: &Sender<Update>) {
    let mut last: Vec<(&'static str, Instant)> = Vec::new();
    let mut up = false;
    let mut have_system = false;
    loop {
        let now = Instant::now();
        let mut due = |name: &'static str, every: Duration| -> bool {
            match last.iter_mut().find(|(n, _)| *n == name) {
                Some((_, at)) if now.duration_since(*at) < every => false,
                Some((_, at)) => {
                    *at = now;
                    true
                }
                None => {
                    last.push((name, now));
                    true
                }
            }
        };
        let visible = Tab::from_index(tab.load(Ordering::SeqCst));
        let sent = if due("status", Duration::from_secs(if up { 1 } else { 2 })) {
            let s = client.get::<Status>("/api/status").map(Box::new);
            up = s.is_ok();
            tx.send(Update::Status(s))
        } else {
            Ok(())
        };
        if sent.is_err() {
            return;
        }
        if up {
            if due("pairing", Duration::from_secs(5)) {
                let _ = tx.send(Update::Pairing(client.get("/api/console").ok()));
            }
            if due(
                "system",
                Duration::from_secs(if have_system { 60 } else { 5 }),
            ) && let Ok(s) = client.get::<System>("/api/system")
            {
                have_system = true;
                let _ = tx.send(Update::System(s));
            }
            if visible == Tab::Status
                && due("telemetry", Duration::from_secs(5))
                && let Ok(t) = client.get::<TelemetryPage>("/api/telemetry?points=600")
            {
                let _ = tx.send(Update::Telemetry(t.rows));
            }
            if matches!(visible, Tab::Results | Tab::Test) && due("results", Duration::from_secs(5))
            {
                let _ = tx.send(Update::Results(client.get("/api/results")));
            }
            if visible == Tab::Log
                && due("events", Duration::from_secs(2))
                && let Ok(e) = client.get::<Events>("/api/events?tail=500")
            {
                let _ = tx.send(Update::Events(e));
            }
            if matches!(visible, Tab::Test | Tab::Results) && due("checks", Duration::from_secs(2))
            {
                let _ = tx.send(Update::Checks(client.get("/api/checks?limit=20")));
            }
            if visible == Tab::Session
                && due("config", Duration::from_secs(10))
                && let Ok(c) = client.get::<ConfigPage>("/api/config")
            {
                let _ = tx.send(Update::Config(c));
            }
        }
        match kick.recv_timeout(Duration::from_millis(200)) {
            Ok(()) => {
                while kick.try_recv().is_ok() {}
                last.clear();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn apply(app: &mut App, u: Update) {
    let now = Instant::now();
    match u {
        Update::Status(Ok(s)) => {
            app.live_sample(&s);
            app.status = Some(*s);
            app.down = None;
            let cores = app.cores();
            app.form.set_cores(&cores);
        }
        Update::Status(Err(e)) => app.down = Some(e),
        Update::Pairing(p) => app.pairing = p,
        Update::Telemetry(rows) => app.history(rows),
        Update::Results(r) => app.results = Some(r),
        Update::Events(e) => app.events = e.events,
        Update::Checks(c) => app.checks = Some(c),
        Update::System(s) => {
            app.system = Some(s);
            let cores = app.cores();
            app.form.set_cores(&cores);
        }
        Update::Config(c) => app.config = Some(c),
        Update::Answer(action, result) => app.answered(&action, result, now),
    }
}

/// The keys the console uses; `None` for every other.
#[allow(clippy::wildcard_enum_match_arm)]
fn key_of(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Backspace => Key::Backspace,
        _ => return None,
    })
}

fn run(
    terminal: &mut ratatui::DefaultTerminal,
    target: Target,
    linux: bool,
) -> std::io::Result<()> {
    let mut app = App::new(target.to_string(), linux);
    let theme = if linux {
        ui::Theme::linux()
    } else {
        ui::Theme::rgb()
    };
    let tab = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel::<Update>();
    let (kick_tx, kick_rx) = mpsc::channel::<()>();
    {
        let (client, tab, tx) = (Client::new(target.clone())?, Arc::clone(&tab), tx.clone());
        std::thread::Builder::new()
            .name("poll".into())
            .spawn(move || poll(&client, &tab, &kick_rx, &tx))?;
    }
    loop {
        terminal.draw(|f| ui::draw(f, &app, &theme, Instant::now()))?;
        if event::poll(Duration::from_millis(200))?
            && let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            let now = Instant::now();
            if k.modifiers.contains(KeyModifiers::CONTROL) {
                if k.code == KeyCode::Char('c') {
                    return Ok(());
                }
                if k.code == KeyCode::Char('l') {
                    terminal.clear()?;
                }
            } else if let Some(key) = key_of(k.code)
                && let Some(action) = app.key(key, now)
            {
                app.busy = Some(action.clone());
                let (target, tx, kick) = (target.clone(), tx.clone(), kick_tx.clone());
                std::thread::spawn(move || {
                    let (method, path, body) = action.request();
                    let result = Client::new(target)
                        .map_err(|e| Fail::Down(e.to_string()))
                        .and_then(|c| c.send(method, path, &body));
                    let _ = tx.send(Update::Answer(action, result));
                    let _ = kick.send(());
                });
            }
        }
        while let Ok(u) = rx.try_recv() {
            apply(&mut app, u);
        }
        // A key or an answer (a recheck opens Run a test) changed the screen: the poller
        // reads what it shows at once.
        if tab.swap(app.tab.index(), Ordering::SeqCst) != app.tab.index() {
            let _ = kick_tx.send(());
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let target = match parse_args(&args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("zencurve-console: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Only the Linux console understands its palette sequence; other terminals get the
    // theme's colours directly.
    let linux = std::env::var("TERM").is_ok_and(|t| t == "linux");
    let mut terminal = ratatui::init();
    if linux {
        let mut out = std::io::stdout();
        let set: String = PALETTE
            .iter()
            .enumerate()
            .map(|(i, rgb)| format!("\x1b]P{i:x}{rgb}"))
            .collect();
        let _ = out.write_all(set.as_bytes()).and_then(|()| out.flush());
        let _ = terminal.clear();
    }
    let result = run(&mut terminal, target, linux);
    if linux {
        // Back to the kernel's palette.
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b]R").and_then(|()| out.flush());
    }
    ratatui::restore();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("zencurve-console: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn arguments_name_the_daemon() {
        let a = |v: &[&str]| parse_args(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert!(
            matches!(a(&[]).unwrap(), Target::Socket(p) if p == std::path::Path::new(DEFAULT_SOCKET))
        );
        assert!(
            matches!(a(&["--url", "http://127.0.0.1:8080/"]).unwrap(), Target::Tcp(h) if h == "127.0.0.1:8080")
        );
        assert!(matches!(a(&["--url", "http://box"]).unwrap(), Target::Tcp(h) if h == "box:80"));
        assert!(a(&["--url", "https://box"]).is_err());
        assert!(a(&["--socket"]).is_err());
    }
}
