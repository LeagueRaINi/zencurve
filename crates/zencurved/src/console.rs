//! The tty1 status screen (hardware only): where to point a browser, the token, what the
//! tuner does and why it stopped (I8).

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use crate::api::{self, PhaseJson, StatusJson};
use crate::shared::Shared;
use crate::sysinfo;

const TTY: &str = "/dev/tty1";
const PERIOD: Duration = Duration::from_secs(2);

fn phase_text(p: PhaseJson) -> String {
    match p {
        PhaseJson::Preflight => "preflight (stock stability check)".into(),
        PhaseJson::Searching => "searching".into(),
        PhaseJson::Validating { index, of, .. } => format!("validating, stage {index} of {of}"),
        PhaseJson::Hunting => "crash hunt".into(),
        PhaseJson::Paused => "paused".into(),
        PhaseJson::Quarantined => "quarantined".into(),
        PhaseJson::Complete => "complete".into(),
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

pub fn render(s: &StatusJson, urls: &[String], token: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "zencurve {}  -  Curve Optimizer tuner",
        s.daemon.version
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Web UI:  {}", urls.join("   "));
    let _ = writeln!(out, "Token:   {token}");
    let _ = writeln!(out);
    let _ = writeln!(out, "State:   {}", s.daemon.state);
    if let Some(r) = &s.daemon.reason {
        let _ = writeln!(out, "Reason:  {r}");
    }
    match &s.session {
        Some(sess) => {
            let _ = writeln!(
                out,
                "Session: #{}  {} ({})",
                sess.id,
                sess.phase
                    .map_or_else(|| "cannot be loaded here".into(), phase_text),
                sess.status
            );
            let reason = sess.reason.as_ref().or(sess.status_reason.as_ref());
            if let Some(r) = reason.filter(|r| Some(*r) != s.daemon.reason.as_ref()) {
                let _ = writeln!(out, "         {r}");
            }
        }
        None => {
            let _ = writeln!(out, "Session: none (start one from the web UI)");
        }
    }
    if let Some(t) = &s.test {
        let _ = writeln!(
            out,
            "Test:    {}  ({:.0}/{:.0} s)",
            t.label, t.elapsed_s, t.duration_s
        );
    }
    if let Some(w) = &s.wait {
        let _ = writeln!(out, "Waiting: {}", w.reason);
    }
    let _ = writeln!(
        out,
        "Tctl:    {}   Package: {}",
        s.telemetry
            .tctl_c
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.1} C")),
        s.telemetry
            .package_w
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.1} W"))
    );
    if !s.cores.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{:<8} {:<20} {:>7} {:>6} {:>7} {:>8}",
            "BIOS", "Phase", "Current", "Best", "Crashes", "Tested"
        );
        for c in &s.cores {
            let _ = writeln!(
                out,
                "{:<8} {:<20} {:>7} {:>6} {:>7} {:>7.0}m{}",
                format!("Core {}", c.core.0),
                c.phase.as_str(),
                c.current,
                opt(c.best),
                c.crash_count,
                c.tested_s / 60.0,
                if c.in_test { "  <- testing" } else { "" }
            );
        }
    }
    out
}

fn urls(shared: &Shared) -> Vec<String> {
    let port = if shared.port == 80 {
        String::new()
    } else {
        format!(":{}", shared.port)
    };
    let mut out: Vec<String> = sysinfo::addresses()
        .into_iter()
        .map(|a| format!("http://{a}{port}/"))
        .collect();
    out.push(format!("http://zencurve.local{port}/"));
    out
}

pub fn spawn(shared: Arc<Shared>) {
    let spawned = std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            let mut warned = false;
            while !shared.shutdown.is_cancelled() {
                let screen = render(&api::status(&shared), &urls(&shared), &shared.token);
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
