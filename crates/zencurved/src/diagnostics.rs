//! `GET /api/diagnostics`: one text for the owner to send along when something is wrong.
//! The `zencurved probe` report (`probe::report`, the same code as the CLI), what the
//! daemon is doing, and the journal of this boot and of the one before. Read-only; built
//! on a blocking worker, one at a time, every external command with a deadline and a size
//! cap.

use std::fmt::Write as _;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use zc_core::UnixMillis;

use crate::shared::{Activity, Shared, VERSION, lock};
use crate::{api, probe, sysinfo};

/// The whole text is at most this long.
pub const MAX_BYTES: usize = 2 << 20;
/// Each journal part is at most this long (three parts and the report fit `MAX_BYTES`).
const PART_BYTES: usize = 600 << 10;
const JOURNAL_LINES: &str = "400";
/// The newest kernel warnings of this boot (a broken device can log thousands).
const KERNEL_LINES: &str = "2000";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

static BUSY: AtomicBool = AtomicBool::new(false);

/// The right to build the text: one request at a time (a second one would start the same
/// commands again while the first still runs).
#[derive(Debug)]
pub struct Turn(());

impl Turn {
    pub fn take() -> Option<Turn> {
        (!BUSY.swap(true, Ordering::SeqCst)).then_some(Turn(()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}

/// `ms` as year, month (1-12), day and seconds into the day, UTC (days to a civil date
/// after Howard Hinnant).
fn civil(ms: UnixMillis) -> (i64, i64, i64, i64) {
    let secs = i64::try_from(ms.0 / 1000).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, rem)
}

/// `ms` as `18 Dec` (UTC).
pub(crate) fn day_month(ms: UnixMillis) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (_, month, day, _) = civil(ms);
    let name = usize::try_from(month - 1)
        .ok()
        .and_then(|m| MONTHS.get(m))
        .copied()
        .unwrap_or("?");
    format!("{day} {name}")
}

/// `ms` as `2026-12-15 08:04:11 UTC`.
pub(crate) fn utc(ms: UnixMillis) -> String {
    let (year, month, day, rem) = civil(ms);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `program args…`: its output (stdout and stderr together), at most `cap` bytes of it
/// and `timeout` of time. What could not be had is said in the text.
fn command_output(program: &str, args: &[&str], timeout: Duration, cap: usize) -> String {
    use std::os::unix::process::CommandExt as _;
    let pipe =
        std::io::pipe().and_then(|(reader, writer)| Ok((reader, writer.try_clone()?, writer)));
    let (reader, out, err) = match pipe {
        Ok(p) => p,
        Err(e) => return format!("(not available: {e})\n"),
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
    let spawned = command.spawn();
    // The command holds the pipe's writing ends: once it is gone, the reader sees the end
    // when the program does.
    drop(command);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return format!("(not available: {program}: {e})\n"),
    };
    let (tx, rx) = mpsc::channel();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let read = std::thread::Builder::new()
        .name("diagnostics-read".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = reader.take(limit).read_to_end(&mut bytes);
            let _ = tx.send(bytes);
        });
    if let Err(e) = read {
        crate::platform::stop_group(&mut child, Duration::ZERO);
        return format!("(not available: {e})\n");
    }
    let (mut bytes, timed_out) = match rx.recv_timeout(timeout) {
        Ok(bytes) => (bytes, false),
        Err(_) => {
            crate::platform::stop_group(&mut child, Duration::from_secs(1));
            (
                rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default(),
                true,
            )
        }
    };
    let cut = bytes.len() > cap;
    bytes.truncate(cap);
    // Finished, or still writing past the cap: either way it ends here (a program that
    // has exited is only reaped).
    let status = match child.try_wait() {
        Ok(Some(status)) => Some(status),
        Ok(None) | Err(_) if cut || timed_out => {
            crate::platform::stop_group(&mut child, Duration::from_secs(1));
            None
        }
        Ok(None) | Err(_) => child.wait().ok(),
    };
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if cut {
        let _ = writeln!(text, "(cut after {} KiB)", cap >> 10);
    }
    if timed_out {
        let _ = writeln!(
            text,
            "({program} did not finish within {} s)",
            timeout.as_secs()
        );
    } else if let Some(status) = status.filter(|s| !s.success()) {
        let _ = writeln!(text, "({program} ended with {status})");
    } else if text.is_empty() {
        text.push_str("(nothing)\n");
    }
    text
}

fn journal(args: &[&str]) -> String {
    let mut all = vec!["--no-pager", "-o", "short-monotonic"];
    all.extend_from_slice(args);
    command_output("journalctl", &all, COMMAND_TIMEOUT, PART_BYTES)
}

/// `--simulate`: what the probe would say about the simulated machine.
fn simulated_probe(shared: &Shared) -> String {
    let mut out = format!("zencurved {VERSION} probe (simulated machine, no hardware was read)\n");
    let t = &shared.topo;
    let _ = writeln!(
        out,
        "cpu: {} (family {:#x}, model {:#x})",
        t.cpu_model, t.family, t.model
    );
    let _ = writeln!(
        out,
        "SMU version: {}; CO range: {}",
        shared.smu_version.as_deref().unwrap_or("unknown"),
        shared
            .co_range
            .map_or_else(|| "unknown".to_owned(), |(lo, hi)| format!("{lo}..={hi}"))
    );
    let _ = writeln!(
        out,
        "\n{:<8} {:<10} {:>4} {:>6}",
        "BIOS", "CPUs", "CCD", "CO"
    );
    for c in &t.cores {
        let cpus: Vec<String> = c.cpus.iter().map(|x| x.0.to_string()).collect();
        let co = shared.co.as_ref().map_or_else(
            || "-".to_owned(),
            |co| {
                co.0.get(c.id)
                    .map_or_else(|e| format!("error: {e}"), |v| v.to_string())
            },
        );
        let _ = writeln!(
            out,
            "{:<8} {:<10} {:>4} {:>6}",
            format!("Core {}", c.id.0),
            cpus.join(","),
            c.ccd,
            co
        );
    }
    out
}

/// The text. Blocking (seconds; every part has its own deadline).
pub fn build(shared: &Shared, turn: &Turn) -> String {
    compose(shared, turn, false)
}

/// The text the daemon makes by itself (the ZENCURVE drive's copy at start): the SMU is
/// not asked for the PBO state, which only the first start of a boot does unasked; what
/// that start read is shown instead.
pub fn build_unasked(shared: &Shared, turn: &Turn) -> String {
    compose(shared, turn, true)
}

fn compose(shared: &Shared, _turn: &Turn, unasked: bool) -> String {
    let status = api::status(shared);
    let mut out = String::new();
    let _ = writeln!(out, "zencurve diagnostics");
    let _ = writeln!(out, "generated: {}", utc(UnixMillis::now()));
    let _ = writeln!(
        out,
        "daemon: zencurved {VERSION}{}, state {}{}",
        if shared.simulate { " (simulated)" } else { "" },
        status.daemon.state,
        status
            .daemon
            .reason
            .as_ref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    );
    let _ = writeln!(
        out,
        "host: {}, addresses {}",
        sysinfo::hostname().unwrap_or_else(|| "unknown".into()),
        sysinfo::addresses().join(", ")
    );
    let _ = writeln!(
        out,
        "machine profile: {}{}; board identified by {:?}, CPU by {:?}",
        status
            .machine
            .id
            .map_or_else(|| "none (no data store)".to_owned(), |id| id.to_string()),
        if status.machine.undecided {
            ", CPU undecided"
        } else {
            ""
        },
        shared.identity.board.id_kind,
        shared.identity.cpu.id_kind
    );
    if let Some(s) = &status.session {
        let _ = writeln!(
            out,
            "session: #{} {}{}",
            s.id,
            s.status,
            s.status_reason
                .as_ref()
                .or(s.reason.as_ref())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        );
    }
    if let Some(t) = &status.test {
        let _ = writeln!(
            out,
            "test: {} ({:.0}/{:.0} s)",
            t.label, t.elapsed_s, t.duration_s
        );
    }

    out.push_str("\n== Hardware probe ==\n");
    if shared.simulate {
        out.push_str(&simulated_probe(shared));
    } else {
        // (No PBO query while a test or test run executes: see `probe::Held::pbo_busy`.)
        let testing = matches!(
            lock(&shared.view).activity,
            Activity::Running | Activity::Checking
        );
        let at_startup = lock(&shared.pbo_at_startup).clone();
        let why = if testing {
            Some("a test is running")
        } else if unasked {
            Some("this copy was made by the daemon itself, not asked for")
        } else {
            None
        };
        out.push_str(&probe::report(Some(&probe::Held {
            smu_version: shared.smu_version.as_deref(),
            co_range: shared.co_range,
            co: shared.co.as_ref().map(|co| co.0.as_ref()),
            fatal: shared.fatal(),
            tools: shared.tools.as_deref(),
            pbo_busy: why.map(|why| (why, at_startup.as_deref())),
        })));
    }

    let parts: [(&str, &[&str]); 3] = [
        (
            "Journal, this boot (last 400 lines)",
            &["-b", "0", "-n", JOURNAL_LINES],
        ),
        (
            "Journal, previous boot (last 400 lines)",
            &["-b", "-1", "-n", JOURNAL_LINES],
        ),
        (
            "Kernel warnings and errors, this boot",
            &["-k", "-b", "0", "-p", "warning", "-n", KERNEL_LINES],
        ),
    ];
    for (title, args) in parts {
        let _ = writeln!(out, "\n== {title} ==");
        if shared.simulate {
            out.push_str("(not read: the daemon runs a simulated machine)\n");
        } else {
            out.push_str(&journal(args));
        }
    }
    if out.len() > MAX_BYTES {
        let mut end = MAX_BYTES;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("\n(cut: the text was longer than 2 MiB)\n");
    }
    // A copy on the ZENCURVE drive, readable on any PC.
    crate::exchange::keep_diagnostics(&out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Diagnostics must come back whatever `journalctl` does: output far beyond the cap
    /// is cut (the program would otherwise block on a full pipe for ever), a program that
    /// hangs is stopped at its deadline, and a failure is said, not hidden.
    #[test]
    fn a_command_that_floods_hangs_or_fails_never_holds_the_text_up() {
        let sh = |script: &str, timeout_ms: u64, cap: usize| {
            let started = Instant::now();
            let text = command_output(
                "sh",
                &["-c", script],
                Duration::from_millis(timeout_ms),
                cap,
            );
            (text, started.elapsed())
        };
        let (text, took) = sh("yes line | head -c 4000000; sleep 30", 10_000, 4096);
        assert!(
            text.len() < 4096 + 64 && text.contains("(cut after 4 KiB)"),
            "{text}"
        );
        assert!(took < Duration::from_secs(5), "waited {took:?} for a flood");

        let (text, took) = sh("echo before; sleep 30", 300, 4096);
        assert!(
            text.starts_with("before\n") && text.contains("did not finish"),
            "{text}"
        );
        assert!(took < Duration::from_secs(5), "waited {took:?} for a hang");

        let (text, _) = sh("echo no journal >&2; exit 3", 10_000, 4096);
        assert!(
            text.starts_with("no journal\n") && text.contains("ended with"),
            "{text}"
        );
    }
}
