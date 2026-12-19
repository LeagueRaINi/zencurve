//! Drawing an `App` with ratatui. Every screen adapts to the console size (80x25 at the
//! least). Only code page 437 glyphs are drawn (the Linux console's font), and no bold or
//! blink (on the Linux console they change the colour).

use std::collections::BTreeMap;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table};
use serde_json::Value;

use crate::app::{
    App, BACKENDS, CheckForm, FFTS, Field, MODES, Preset, SHAPES, TORTURE_MINUTES, Tab, Tone,
};
use crate::client::Fail;
use crate::glyph::clean;
use crate::model::{Check, Contradiction, Core, Status, load_name, workload_text};
use crate::qr;

#[derive(Debug, Clone)]
pub struct Theme {
    pub bg: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub warn: Color,
    pub bad: Color,
    /// The field or item under the cursor.
    pub sel: Color,
    /// The area under a graph's line (a dark accent; also a background colour).
    pub fill: Color,
    /// Where a graph has no data (the hatching of a gap).
    pub grid: Color,
}

impl Theme {
    /// The Linux console after `palette::set` (indexes into the web theme's colours).
    pub fn linux() -> Self {
        Self {
            bg: Color::Reset,
            text: Color::Indexed(15),
            dim: Color::Indexed(7),
            faint: Color::Indexed(8),
            accent: Color::Indexed(2),
            warn: Color::Indexed(3),
            bad: Color::Indexed(1),
            sel: Color::Indexed(4),
            // Background colours on the Linux console are 0-7 only: the fill is slot 6.
            fill: Color::Indexed(6),
            grid: Color::Indexed(5),
        }
    }

    /// Any other terminal: the web theme's colours directly.
    pub fn rgb() -> Self {
        Self {
            bg: Color::Rgb(0x0b, 0x0c, 0x0f),
            text: Color::Rgb(0xf0, 0xf1, 0xf4),
            dim: Color::Rgb(0xae, 0xb2, 0xba),
            faint: Color::Rgb(0x87, 0x8c, 0x96),
            accent: Color::Rgb(0x4b, 0xdc, 0xbf),
            warn: Color::Rgb(0xe9, 0xb4, 0x4c),
            bad: Color::Rgb(0xf2, 0x62, 0x5f),
            sel: Color::Rgb(0x23, 0x27, 0x30),
            fill: Color::Rgb(0x1a, 0x4a, 0x41),
            grid: Color::Rgb(0x3a, 0x3f, 0x4a),
        }
    }

    fn fg(&self, c: Color) -> Style {
        Style::new().fg(c)
    }

    fn tone(&self, t: Tone) -> Style {
        match t {
            Tone::Good => self.fg(self.accent),
            Tone::Warn => self.fg(self.warn),
            Tone::Bad => self.fg(self.bad),
        }
    }
}

/// Width of the label column of the status and form rows.
const LABEL: usize = 10;

fn span(text: impl Into<String>, style: Style) -> Span<'static> {
    Span::styled(text.into(), style)
}

/// `text` (from the daemon) cleaned and wrapped to `width`, every line after the first
/// indented by `indent`.
fn wrap(text: &str, width: usize, indent: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    let opts = textwrap::Options::new(width.max(indent + 8))
        .subsequent_indent(&pad)
        .break_words(true);
    textwrap::wrap(&clean(text), opts)
        .into_iter()
        .map(|c| c.into_owned())
        .collect()
}

/// `label` padded to the label column, then `text` wrapped under it.
fn row(th: &Theme, label: &str, text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    let mut lines = wrap(&format!("{label:<LABEL$}{text}"), width, LABEL).into_iter();
    let mut out = Vec::new();
    if let Some(first) = lines.next() {
        let (l, r) = first.split_at(first.len().min(LABEL));
        out.push(Line::from(vec![span(l, th.fg(th.faint)), span(r, style)]));
    }
    out.extend(lines.map(|l| Line::from(span(l, style))));
    out
}

/// A Curve Optimizer offset as the BIOS shows it: positive values with their `+`.
pub fn co_text(v: i32) -> String {
    if v > 0 {
        format!("+{v}")
    } else {
        v.to_string()
    }
}

/// An optional offset: `-` when there is none.
fn co_or_dash(v: Option<i32>) -> String {
    v.map_or_else(|| "-".to_owned(), co_text)
}

pub fn utc(ms: u64) -> time::OffsetDateTime {
    let secs = i64::try_from(ms / 1000).unwrap_or(0);
    time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}

/// `14:03:27`.
pub fn clock(ms: u64) -> String {
    let t = utc(ms);
    format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
}

/// `Dec 16 14:03`.
pub fn date_time(ms: u64) -> String {
    let t = utc(ms);
    let month = format!("{:?}", t.month());
    format!(
        "{} {:2} {:02}:{:02}",
        month.get(..3).unwrap_or(&month),
        t.day(),
        t.hour(),
        t.minute()
    )
}

/// `4:05`, `1:02:03`.
pub fn duration(s: f64) -> String {
    let s = s.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `0-7`, `0,3,6,7`, `0-3,8`.
pub fn cores_text(cores: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cores.len() {
        let mut j = i;
        while j + 1 < cores.len() && cores[j + 1] == cores[j] + 1 {
            j += 1;
        }
        parts.push(if j > i + 1 {
            format!("{}-{}", cores[i], cores[j])
        } else if j == i + 1 {
            format!("{},{}", cores[i], cores[j])
        } else {
            cores[i].to_string()
        });
        i = j + 1;
    }
    parts.join(",")
}

fn phase_name(p: &str) -> String {
    match p {
        "hardening_t1" | "hardening_t2" => "hardening".into(),
        "backoff_preconfirm" | "backoff_confirming" => "backing off".into(),
        p => p.replace('_', " "),
    }
}

fn session_phase(s: &crate::model::Session) -> String {
    let Some(p) = &s.phase else {
        return "cannot be loaded here".into();
    };
    match p.kind.as_str() {
        "preflight" => "stock check".into(),
        // Stage 0: a validate-again session hardens every core again before stage 1.
        "validating" => match (p.index.or(p.stage), p.of) {
            (Some(0), _) => "hardening again".into(),
            (Some(i), Some(of)) => format!("validating {i}/{of}"),
            _ => "validating".into(),
        },
        "hunting" => "crash hunt".into(),
        k => k.into(),
    }
}

/// `searching`, `completed`, `validating 4/7 (paused)`, `hardening again (validates #1's
/// values again)`.
fn session_text(s: &crate::model::Session) -> String {
    let text = match s.status.as_str() {
        "completed" => "completed".into(),
        "running" => session_phase(s),
        st => format!("{} ({st})", session_phase(s)),
    };
    match s.validated_from {
        Some(id) => format!("{text} (validates #{id}'s values again)"),
        None => text,
    }
}

fn state_style(th: &Theme, state: &str) -> Style {
    match state {
        "running" | "checking" | "complete" => th.fg(th.accent),
        "paused" | "quarantined" | "waiting" | "fetching_tools" | "starting" => th.fg(th.warn),
        "error" => th.fg(th.bad),
        _ => th.fg(th.text),
    }
}

fn bar_text(done: f64, width: usize) -> String {
    let filled = ((done.clamp(0.0, 1.0)) * width as f64).round() as usize;
    format!(
        "{}{}",
        "\u{2588}".repeat(filled),
        "\u{2591}".repeat(width - filled.min(width))
    )
}

pub fn draw(f: &mut Frame, app: &App, th: &Theme, now: Instant) {
    let area = f.area();
    f.render_widget(Block::new().style(Style::new().bg(th.bg).fg(th.text)), area);
    if area.height < 4 || area.width < 20 {
        return;
    }
    let header = Rect::new(area.x, area.y, area.width, 1);
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 3);
    let notice = Rect::new(area.x, area.y + area.height - 2, area.width, 1);
    let help = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
    draw_header(f, app, th, header);
    // One blank column at the left edge.
    let body = Rect::new(
        body.x + 1,
        body.y + 1,
        body.width.saturating_sub(2),
        body.height.saturating_sub(1),
    );
    if let Some(down) = &app.down {
        draw_down(f, app, th, body, &down.to_string());
    } else if app.status.is_none() {
        f.render_widget(
            Paragraph::new(span("Connecting to the daemon...", th.fg(th.dim))),
            body,
        );
    } else {
        match app.tab {
            Tab::Status => draw_status(f, app, th, body),
            Tab::Session => draw_session(f, app, th, body),
            Tab::Test => draw_test(f, app, th, body),
            Tab::Results => draw_results(f, app, th, body),
            Tab::Log => draw_log(f, app, th, body),
        }
    }
    draw_notice(f, app, th, notice, now);
    draw_help(f, app, th, help);
}

fn draw_header(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let mut spans = vec![span(" zencurve ", th.fg(th.accent))];
    for t in Tab::ALL {
        let style = if t == app.tab {
            Style::new().fg(th.text).bg(th.sel)
        } else {
            th.fg(th.faint)
        };
        spans.push(span(format!(" {} {} ", t.index() + 1, t.title()), style));
    }
    let tabs_w: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    let (state, style, simulate) = match (&app.status, &app.down) {
        (_, Some(_)) => ("not reachable".to_owned(), th.fg(th.bad), false),
        (Some(s), None) => (
            s.daemon.state.replace('_', " "),
            state_style(th, &s.daemon.state),
            s.daemon.simulate,
        ),
        (None, None) => (String::new(), th.fg(th.faint), false),
    };
    let room = usize::from(area.width).saturating_sub(tabs_w + 2);
    let text = if simulate && state.len() + 12 <= room {
        format!("{state} (simulated)")
    } else if state.len() <= room {
        state
    } else {
        return;
    };
    let w = u16::try_from(text.len() + 1).unwrap_or(0);
    let r = Rect::new(area.x + area.width - w, area.y, w, 1);
    f.render_widget(Paragraph::new(span(text, style)), r);
}

fn draw_down(f: &mut Frame, app: &App, th: &Theme, area: Rect, why: &str) {
    let w = usize::from(area.width);
    let mut lines = vec![
        Line::from(span("The tuner is not answering.", th.fg(th.bad))),
        Line::default(),
    ];
    for (text, style) in [
        (format!("zencurve-console reaches zencurved at {}: {why}", app.target), th.fg(th.dim)),
        ("Trying again every 2 seconds. The daemon may still be starting (it waits for the data partition), restarting, or stopped.".to_owned(), th.fg(th.dim)),
        (String::new(), th.fg(th.dim)),
        ("Alt+F2 opens a root shell on this machine. There, journalctl -u zencurved shows why, and systemctl status zencurved what it does now.".to_owned(), th.fg(th.text)),
    ] {
        if text.is_empty() {
            lines.push(Line::default());
            continue;
        }
        lines.extend(wrap(&text, w, 0).into_iter().map(|l| Line::from(span(l, style))));
    }
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_notice(f: &mut Frame, app: &App, th: &Theme, area: Rect, now: Instant) {
    let line = if let Some(p) = app.confirm_prompt(now) {
        span(format!(" {p}"), th.fg(th.warn))
    } else if let Some(a) = &app.busy {
        span(format!(" {}", a.doing()), th.fg(th.dim))
    } else if let Some(n) = app.current_notice(now) {
        span(format!(" {}", clean(&n.text)), th.tone(n.tone))
    } else {
        return;
    };
    f.render_widget(Paragraph::new(line), area);
}

fn draw_help(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let keys: &[(&str, &str)] = match app.tab {
        Tab::Status => &[("1-5", "screens"), ("q", "pairing code")],
        Tab::Session => &[
            ("S", "start"),
            ("P", "pause"),
            ("R", "resume"),
            ("X", "stop"),
            ("O", "power off when done"),
            ("C", "check again"),
            ("B", "BIOS"),
        ],
        Tab::Test => &[
            ("\u{2191}\u{2193}", "field"),
            ("\u{2190}\u{2192}", "change"),
            ("Space", "core"),
            ("A", "all"),
            ("0-9 + -", "type"),
            ("Enter", "run"),
            ("X", "stop run"),
            ("Tab", "screens"),
        ],
        Tab::Results => &[
            ("V", "recheck these values"),
            ("A", "validate again"),
            ("1-5", "screens"),
        ],
        Tab::Log => &[("\u{2191}\u{2193} PgUp PgDn", "scroll"), ("End", "newest")],
    };
    let quit: &[(&str, &str)] = if app.linux {
        &[]
    } else {
        &[("Ctrl+C", "quit")]
    };
    let mut spans = vec![span(" ", th.fg(th.faint))];
    let mut used = 1;
    // Whole entries only: the ones that do not fit are left out.
    for (k, what) in keys.iter().chain(quit) {
        let what = format!(" {what}  ");
        let w = k.chars().count() + what.chars().count();
        if used + w > usize::from(area.width) + 2 {
            break;
        }
        used += w;
        spans.push(span(*k, th.fg(th.dim)));
        spans.push(span(what, th.fg(th.faint)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ---------------------------------------------------------------------------------------
// 1 Status

/// State, reason, session, test, wait, tools: the lines of the status column.
fn status_lines(app: &App, s: &Status, th: &Theme, width: usize) -> Vec<Line<'static>> {
    let mut out = row(
        th,
        "State",
        &s.daemon.state.replace('_', " "),
        state_style(th, &s.daemon.state),
        width,
    );
    if let Some(r) = &s.daemon.reason {
        let style = if s.daemon.state == "error" {
            th.fg(th.bad)
        } else {
            th.fg(th.warn)
        };
        out.extend(row(th, "", r, style, width));
    }
    if s.machine.as_ref().is_some_and(|m| m.undecided) {
        out.extend(row(
            th,
            "",
            "This CPU cannot be proven to be the one the sessions were run on: answer in the web UI.",
            th.fg(th.warn),
            width,
        ));
    }
    match &s.session {
        Some(sess) => {
            let mut text = format!("#{}  {}", sess.id, session_text(sess));
            if sess.poweroff_when_done {
                text.push_str(", powers off when done");
            }
            out.extend(row(th, "Session", &text, th.fg(th.text), width));
            let reason = sess.reason.as_ref().or(sess.status_reason.as_ref());
            if let Some(r) = reason.filter(|r| Some(*r) != s.daemon.reason.as_ref()) {
                out.extend(row(th, "", r, th.fg(th.dim), width));
            }
            if !sess.contradicted_cores.is_empty() {
                let k = &sess.contradicted_cores;
                out.extend(row(
                    th,
                    "",
                    &format!(
                        "Not final: a later test failed core{} {} at {} value. 4 Results: A validates again.",
                        if k.len() > 1 { "s" } else { "" },
                        cores_text(k),
                        if k.len() > 1 { "their" } else { "its" }
                    ),
                    th.fg(th.warn),
                    width,
                ));
            }
        }
        None => out.extend(row(
            th,
            "Session",
            if app.can_start() {
                "none yet (2 Session: S starts one)"
            } else if s.daemon.state == "error" {
                "none yet: a session can start once the reason above is fixed"
            } else {
                "none yet"
            },
            th.fg(th.dim),
            width,
        )),
    }
    // Without a session there is no cores table: the ranks on one line.
    if s.cores.is_empty()
        && let Some(best) = best_cores_text(&app.ranks())
    {
        out.extend(row(th, "Cores", &best, th.fg(th.text), width));
    }
    if let Some(t) = &s.test {
        out.extend(row(th, "Test", &t.label, th.fg(th.text), width));
        let left = (t.duration_s - t.elapsed_s).max(0.0);
        // Until one full pass: the bar runs to the most it may take.
        let total = t.full_pass_cap_s.unwrap_or(t.duration_s);
        let done = if total > 0.0 {
            t.elapsed_s / total
        } else {
            0.0
        };
        let text = match t.full_pass_cap_s {
            None => format!("  {} left", duration(left)),
            Some(cap) => {
                let most = duration((cap - t.elapsed_s).max(0.0));
                if left > 0.0 {
                    format!("  {} to {most} left, until one full pass", duration(left))
                } else {
                    format!("  until one full pass, at most {most} left")
                }
            }
        };
        let bar_w = width.saturating_sub(LABEL + text.chars().count()).min(40);
        out.push(Line::from(vec![
            span(" ".repeat(LABEL), th.fg(th.faint)),
            span(bar_text(done, bar_w), th.fg(th.accent)),
            span(text, th.fg(th.dim)),
        ]));
    }
    if let Some(c) = s.check.as_ref().filter(|c| c.running()) {
        let total = c.steps.len();
        let at = c
            .steps
            .iter()
            .position(|st| st.state == "running")
            .map_or(0, |i| i + 1);
        out.extend(row(
            th,
            "Test run",
            &format!(
                "#{}: step {at} of {total}, {} left in all",
                c.id,
                duration(c.left_s(s.test.as_ref()))
            ),
            th.fg(th.text),
            width,
        ));
    }
    if let Some(w) = &s.wait {
        let left = (w.until_at.saturating_sub(s.at)) as f64 / 1000.0;
        out.extend(row(
            th,
            "Waiting",
            &format!("{} ({})", w.reason, duration(left)),
            th.fg(th.warn),
            width,
        ));
    }
    let pending: Vec<String> = s
        .tools
        .iter()
        .filter(|t| t.state != "verified")
        .map(|t| match (t.state.as_str(), t.progress, &t.error) {
            ("downloading", Some(p), _) => format!("{} downloading {:.0} %", t.name, p * 100.0),
            ("failed", _, Some(e)) => format!("{} failed: {e}", t.name),
            (st, _, _) => format!("{} {}", t.name, st.replace('_', " ")),
        })
        .collect();
    if !pending.is_empty() {
        out.extend(row(th, "Tools", &pending.join("; "), th.fg(th.warn), width));
    }
    if let Some(sys) = &app.system {
        if let Some(cs) = &sys.curve_shaper {
            let refused = cs.check.as_ref().is_some_and(|c| c.verdict == "refused");
            let style = th.fg(if refused { th.warn } else { th.dim });
            out.extend(row(th, "Shaper", &shaper_text(cs), style, width));
        }
        if let Some(x) = &sys.exchange {
            let (text, style) = match (&x.error, x.present, x.written_at) {
                (Some(e), _, _) => (format!("ZENCURVE drive: {e}"), th.fg(th.warn)),
                (None, false, _) => ("No ZENCURVE drive on this stick.".to_owned(), th.fg(th.dim)),
                (None, true, Some(at)) => (
                    format!(
                        "ZENCURVE drive: readable copies written {} UTC",
                        date_time(at)
                    ),
                    th.fg(th.dim),
                ),
                (None, true, None) => (
                    "ZENCURVE drive present: nothing written yet".to_owned(),
                    th.fg(th.dim),
                ),
            };
            out.extend(row(th, "Drive", &text, style, width));
        }
    }
    if !app.show_qr() {
        let paired = app.pairing.as_ref().map_or_else(
            || "q shows the pairing code".to_owned(),
            |p| {
                format!(
                    "{} of {} devices paired; q shows the pairing code",
                    p.devices.len(),
                    p.max_devices
                )
            },
        );
        out.extend(row(th, "Pairing", &paired, th.fg(th.faint), width));
    }
    out
}

/// The Curve Shaper check's verdict in a sentence.
fn shaper_text(cs: &crate::model::CurveShaper) -> String {
    if !cs.supported {
        return "The Curve Shaper cannot be written on this CPU.".to_owned();
    }
    let Some(c) = &cs.check else {
        return "Curve Shaper not checked yet (it runs at the first session start).".to_owned();
    };
    if c.verdict == "refused" {
        // The SMU answers every write "prerequisite not met": nothing was measured.
        return "This CPU's firmware refuses Curve Shaper changes at runtime, so zencurve cannot set or zero it here. Keep the Curve Shaper on Auto in the BIOS (or keep the same values) while tuning and when entering the results.".to_owned();
    }
    let verdict = match c.verdict.as_str() {
        "works" => "Curve Shaper works on this CPU",
        "no_effect" => "Curve Shaper has no effect on this CPU",
        "unclear" => "Curve Shaper: the check was unclear",
        "unmeasurable" => "Curve Shaper: Vcore could not be measured",
        _ => "Curve Shaper checked",
    };
    format!("{verdict} (checked {} UTC).", date_time(c.at))
}

/// The cores best first, those of equal rank together: `best first: 0, 1 (#1) · 2 (#2)`.
/// `None` when no core has a rank.
fn best_cores_text(ranks: &BTreeMap<u32, u32>) -> Option<String> {
    let mut by_rank: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for (core, rank) in ranks {
        by_rank.entry(*rank).or_default().push(core.to_string());
    }
    if by_rank.is_empty() {
        return None;
    }
    let groups: Vec<String> = by_rank
        .iter()
        .map(|(rank, cores)| format!("{} (#{rank})", cores.join(", ")))
        .collect();
    Some(format!("best first: {}", groups.join(" \u{00B7} ")))
}

/// Two samples further apart than this have a gap between them (the daemon or the machine
/// was not running); closer ones are one line, also across columns without a sample.
const GAP_MS: u64 = 15_000;

/// Rows of the telemetry block for graphs `graph_h` rows tall: a title line above each
/// graph, a blank line between them, the time axis under the last; a line per metric
/// when 1.
fn telemetry_height(graph_h: u16) -> u16 {
    if graph_h > 1 { 4 * (graph_h + 2) } else { 4 }
}

/// The tallest graphs (2 to 8 rows) whose block fits in `room` rows; 1 when none does.
fn graph_rows(room: u16) -> u16 {
    (2..=8)
        .rev()
        .find(|h| telemetry_height(*h) <= room)
        .unwrap_or(1)
}

/// One telemetry graph.
struct Metric {
    name: &'static str,
    /// What it measures, in plain words.
    what: &'static str,
    now: Option<f64>,
    pick: fn(&crate::model::TelemetryRow) -> Option<f64>,
    /// The scale is never shorter than this: sensor noise must not fill the height.
    min_span: f64,
    unit: &'static str,
    decimals: usize,
}

/// Width of a metric's name.
const METRIC_NAME: usize = 12;

impl Metric {
    /// `  81.7 °C ` / `  5434 MHz`: numbers and units aligned from metric to metric.
    fn value(&self) -> String {
        self.now.map_or_else(
            || format!("{:>6} {:<3}", "-", ""),
            |v| format!("{v:>6.prec$} {:<3}", self.unit, prec = self.decimals),
        )
    }

    fn label(&self, v: f64, decimals: usize) -> String {
        format!("{v:.decimals$} {}", self.unit)
    }
}

/// The telemetry of the last `app::WINDOW_MS`, newest at the right. Graphs `graph_h` rows
/// tall: per metric a title line (name, value now, what it measures), the graph with its
/// scale at the right (top and bottom), and one time axis under the last graph. With
/// `graph_h` 1 (no room for graphs): a line per metric, its value now and the lowest and
/// highest of the window.
fn draw_telemetry(f: &mut Frame, app: &App, s: &Status, th: &Theme, area: Rect, graph_h: u16) {
    let t = &s.telemetry;
    let testing = s.test.as_ref().is_some_and(|t| !t.stressed.is_empty());
    let metrics = [
        Metric {
            name: "Temperature",
            what: "CPU (Tctl)",
            now: t.tctl_c,
            pick: |r| r.tctl_c,
            min_span: 10.0,
            unit: "\u{00B0}C",
            decimals: 1,
        },
        Metric {
            name: "Power",
            what: "whole CPU (package)",
            now: t.package_w,
            pick: |r| r.package_w,
            min_span: 20.0,
            unit: "W",
            decimals: 0,
        },
        Metric {
            name: "Voltage",
            what: "cores (Vcore)",
            now: t.vcore_v,
            pick: |r| r.vcore_v,
            min_span: 0.10,
            unit: "V",
            decimals: 3,
        },
        Metric {
            name: "Clock",
            what: if testing {
                "fastest core under test"
            } else {
                "fastest core"
            },
            now: crate::app::clock_mhz(s),
            pick: |r| r.clock_mhz,
            min_span: 300.0,
            unit: "MHz",
            decimals: 0,
        },
    ];
    let full = graph_h > 1;
    // The scale's labels at the right: `5600 MHz`, `1.35 V`.
    let scale_w: u16 = 9;
    let plot_w = area.width.saturating_sub(scale_w + 1);
    let start = s.at.saturating_sub(crate::app::WINDOW_MS);
    let bottom = area.y + area.height;
    let mut y = area.y;
    for m in &metrics {
        let rows = if full { 1 + graph_h } else { 1 };
        if y + rows > bottom {
            return;
        }
        let samples: Vec<(u64, f64)> = app
            .telemetry
            .iter()
            .filter_map(|r| Some((r.at, (m.pick)(r)?)))
            .collect();
        let mut title = vec![
            span(format!("{:<METRIC_NAME$}", m.name), th.fg(th.dim)),
            span(m.value(), th.fg(th.text)),
        ];
        if full {
            title.push(span(format!("  {}", m.what), th.fg(th.faint)));
        } else {
            // No room for graphs: the lowest and highest value of the window.
            let window = samples
                .iter()
                .filter(|(at, _)| *at > start && *at <= s.at)
                .map(|(_, v)| *v);
            let lo = window.clone().fold(f64::INFINITY, f64::min);
            let hi = window.fold(f64::NEG_INFINITY, f64::max);
            if lo.is_finite() {
                title.push(span(
                    format!(
                        "  last 10 min {lo:.d$} to {}",
                        m.label(hi, m.decimals),
                        d = m.decimals
                    ),
                    th.fg(th.faint),
                ));
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(title)),
            Rect::new(area.x, y, area.width, 1),
        );
        if full
            && plot_w > 0
            && let Some(p) = graph(&samples, s.at, usize::from(plot_w), graph_h, m.min_span)
        {
            let plot = Rect::new(area.x, y + 1, plot_w, graph_h);
            draw_plot(f.buffer_mut(), plot, &p, th);
            let labels = [
                (plot.y, m.label(p.hi, p.decimals)),
                (plot.y + graph_h - 1, m.label(p.lo, p.decimals)),
            ];
            for (ly, text) in labels {
                f.render_widget(
                    Paragraph::new(span(text, th.fg(th.faint))),
                    Rect::new(area.x + plot_w + 1, ly, scale_w, 1),
                );
            }
        }
        y += rows + u16::from(full);
    }
    // The time axis under the last graph.
    let y = y - 1;
    if full && plot_w > 0 && y < bottom {
        let axis = time_axis(&app.telemetry, s.at, usize::from(plot_w));
        let spans: Vec<Span<'static>> = axis
            .into_iter()
            .map(|(text, gap)| span(text, th.fg(if gap { th.dim } else { th.faint })))
            .collect();
        f.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, y, plot_w, 1),
        );
    }
}

/// A telemetry graph: per column its height in half rows (1 to twice the rows; `None`
/// without data) on a scale from `lo` to `hi`, round numbers that hold the data.
#[derive(Debug, PartialEq)]
struct Plot {
    cols: Vec<Option<u16>>,
    lo: f64,
    hi: f64,
    /// Decimals of the scale's labels.
    decimals: usize,
}

/// The column of time `at` (after `start`) in `width` columns of `app::WINDOW_MS`.
fn column(at: u64, start: u64, width: usize) -> usize {
    let i = u128::from(at - start) * width as u128 / u128::from(crate::app::WINDOW_MS);
    usize::try_from(i).unwrap_or(width).min(width - 1)
}

/// `samples` (time, value; oldest first) of the `app::WINDOW_MS` up to `now` in `width`
/// columns `rows` rows tall, newest at the right: each column the average of the samples
/// in its slice of time. A column without a sample between two samples at most `GAP_MS`
/// apart continues the line; any other has none (a gap, or before the data). The scale:
/// at least `min_span`, centred on the data (not below zero for data that is not),
/// widened to round numbers. `None` without data.
fn graph(samples: &[(u64, f64)], now: u64, width: usize, rows: u16, min_span: f64) -> Option<Plot> {
    let start = now.saturating_sub(crate::app::WINDOW_MS);
    if width == 0 || rows == 0 {
        return None;
    }
    let mut sums = vec![(0.0_f64, 0_u32); width];
    let mut bridged = vec![false; width];
    let mut prev: Option<(u64, usize)> = None;
    for &(at, v) in samples {
        if at <= start || at > now {
            continue;
        }
        let i = column(at, start, width);
        sums[i].0 += v;
        sums[i].1 += 1;
        if let Some((p_at, p_i)) = prev
            && at.saturating_sub(p_at) <= GAP_MS
            && i > p_i + 1
        {
            bridged[p_i + 1..i].fill(true);
        }
        prev = Some((at, i));
    }
    let mut cols: Vec<Option<f64>> = Vec::with_capacity(width);
    for (&(sum, n), &bridge) in sums.iter().zip(&bridged) {
        let v = if n > 0 {
            Some(sum / f64::from(n))
        } else if bridge {
            cols.last().copied().flatten()
        } else {
            None
        };
        cols.push(v);
    }
    let lo = cols.iter().flatten().copied().fold(f64::INFINITY, f64::min);
    let hi = cols
        .iter()
        .flatten()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    if !lo.is_finite() {
        return None;
    }
    let (lo, hi, decimals) = scale(lo, hi, min_span);
    let top = 2 * rows - 1;
    let cols = cols
        .iter()
        .map(|c| {
            c.map(|v| {
                let frac = if hi > lo {
                    ((v - lo) / (hi - lo)).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                1 + (frac * f64::from(top)).round() as u16
            })
        })
        .collect();
    Some(Plot {
        cols,
        lo,
        hi,
        decimals,
    })
}

/// The scale for data from `lo` to `hi`: at least `min_span` (centred on the data, not
/// below zero for data that is not), its ends multiples of a round step (1, 2 or 5 times
/// a power of ten, at least a quarter of the span) that hold the data. Bottom, top, and
/// the step's decimals.
fn scale(lo: f64, hi: f64, min_span: f64) -> (f64, f64, usize) {
    let span = (hi - lo).max(min_span);
    let mut bottom = (lo + hi) / 2.0 - span / 2.0;
    if bottom < 0.0 && lo >= 0.0 {
        bottom = 0.0;
    }
    let quarter = span / 4.0;
    let exp = quarter.log10().floor() as i32;
    let (m, exp) = [(1.0, exp), (2.0, exp), (5.0, exp), (1.0, exp + 1)]
        .into_iter()
        .find(|(m, e)| m * 10_f64.powi(*e) >= quarter * (1.0 - 1e-9))
        .unwrap_or((1.0, exp + 1));
    let step = m * 10_f64.powi(exp);
    // A step this small next to the values (1e17 with a span of 0.1) does not move them:
    // the data's own range.
    if step <= lo.abs().max(hi.abs()) * f64::EPSILON * 4.0 {
        return (lo, hi, 0);
    }
    let decimals = usize::try_from(-exp).unwrap_or(0);
    // The bottom on the step nearest the centred one, as many steps as the span needs,
    // one more at either end while the data sticks out (with slack: 1.2 / 0.05 is 23.999...).
    let slack = step * 1e-6;
    let mut bottom = (bottom / step).round() * step;
    while bottom > lo + slack {
        bottom -= step;
    }
    let mut top = bottom + (span / step - 1e-6).ceil() * step;
    while top < hi - slack {
        top += step;
    }
    (bottom, top, decimals)
}

/// Draws `plot` into `area`, each cell two squares (half rows) of the console font: the
/// line in the accent, one square thick, its steps from column to column joined; the area
/// under it in the fill colour; the columns of a gap (no data between data) hatched.
fn draw_plot(buf: &mut ratatui::buffer::Buffer, area: Rect, plot: &Plot, th: &Theme) {
    let first = plot.cols.iter().position(Option::is_some).unwrap_or(0);
    let last = plot.cols.iter().rposition(Option::is_some).unwrap_or(0);
    let mut prev: Option<u16> = None;
    for (i, col) in plot.cols.iter().enumerate() {
        let Ok(dx) = u16::try_from(i) else { break };
        if dx >= area.width {
            break;
        }
        let x = area.x + dx;
        let Some(l) = *col else {
            prev = None;
            if i > first && i < last {
                for y in area.y..area.y + area.height {
                    buf[(x, y)].set_symbol("\u{2591}").set_style(th.fg(th.grid));
                }
            }
            continue;
        };
        // The line's squares in this column: its own, and those that join it to the
        // previous column's (touching it at a corner).
        let (lo, hi) = match prev {
            Some(p) if p > l + 1 => (l, p - 1),
            Some(p) if p + 1 < l => (p + 1, l),
            _ => (l, l),
        };
        prev = Some(l);
        let colour = |half: u16| -> Option<Color> {
            if half > hi {
                None
            } else if half >= lo {
                Some(th.accent)
            } else {
                Some(th.fill)
            }
        };
        for r in 0..area.height {
            let (upper, lower) = (colour(2 * r + 2), colour(2 * r + 1));
            let (symbol, style) = match (upper, lower) {
                (None, None) => continue,
                (Some(u), Some(d)) if u == d => ("\u{2588}", th.fg(u)),
                (Some(u), None) => ("\u{2580}", th.fg(u)),
                (None, Some(d)) => ("\u{2584}", th.fg(d)),
                (Some(u), Some(d)) => ("\u{2580}", th.fg(u).bg(d)),
            };
            buf[(x, area.y + area.height - 1 - r)]
                .set_symbol(symbol)
                .set_style(style);
        }
    }
}

/// The time axis under `width` graph columns: `10 min ago` at the left, `5 min ago` in
/// the middle, `now` at the right, and under every gap in `rows` why it is there:
/// `restart` when the machine started again in it, else `no data`. Pieces of text, `true`
/// for those that name a gap.
fn time_axis(rows: &[crate::model::TelemetryRow], now: u64, width: usize) -> Vec<(String, bool)> {
    let start = now.saturating_sub(crate::app::WINDOW_MS);
    let mut line = vec![(' ', false); width];
    // Text goes only where it fits whole, the gaps' first.
    let mut put = |text: &str, at: usize, gap: bool| {
        let n = text.chars().count();
        if at + n <= width && line[at..at + n].iter().all(|(c, _)| *c == ' ') {
            for (cell, c) in line[at..at + n].iter_mut().zip(text.chars()) {
                *cell = (c, gap);
            }
        }
    };
    if width > 0 {
        let in_window: Vec<_> = rows
            .iter()
            .filter(|r| r.at > start && r.at <= now)
            .collect();
        for w in in_window.windows(2) {
            let (a, b) = (w[0], w[1]);
            if b.at.saturating_sub(a.at) <= GAP_MS {
                continue;
            }
            let (from, to) = (column(a.at, start, width) + 1, column(b.at, start, width));
            let restart = matches!((&a.boot_id, &b.boot_id), (Some(x), Some(y)) if x != y);
            let text = if restart { "restart" } else { "no data" };
            let n = text.chars().count();
            if to >= from + n {
                put(text, from + (to - from - n) / 2, true);
            }
        }
    }
    put("10 min ago", 0, false);
    put("now", width.saturating_sub(3), false);
    if width >= 40 {
        put("5 min ago", (width - 9) / 2, false);
    }
    let mut out: Vec<(String, bool)> = Vec::new();
    for (c, gap) in line {
        match out.last_mut() {
            Some((text, g)) if *g == gap => text.push(c),
            _ => out.push((c.to_string(), gap)),
        }
    }
    out
}

fn core_mark(c: &Core) -> char {
    if c.phase == "excluded" {
        'x'
    } else if c.in_test {
        '*'
    } else {
        ' '
    }
}

/// Every core as a cell `3* -24/-26`, as many to a line as fit.
fn cores_grid(s: &Status, th: &Theme, width: usize, rows: usize) -> Vec<Line<'static>> {
    let cell = 13;
    let per = (width / cell).max(1);
    let mut out = vec![Line::from(span(
        "Cores now/best (* in test, x excluded)",
        th.fg(th.faint),
    ))];
    for chunk in s.cores.chunks(per).take(rows.saturating_sub(1)) {
        let spans: Vec<Span<'static>> = chunk
            .iter()
            .map(|c| {
                let best = co_or_dash(c.best);
                let style = if c.in_test {
                    th.fg(th.accent)
                } else {
                    th.fg(th.text)
                };
                span(
                    format!(
                        "{:<cell$}",
                        format!(
                            "{:>2}{} {:>3}/{best}",
                            c.core,
                            core_mark(c),
                            co_text(c.current)
                        )
                    ),
                    style,
                )
            })
            .collect();
        out.push(Line::from(spans));
    }
    out
}

/// The cores with their rank by factory rating (`#1` = the CPU's best core, in the accent
/// colour; `#1=` shared with another core); the rank column only when `/api/system` knows
/// the ranks.
fn cores_table<'a>(s: &'a Status, ranks: &BTreeMap<u32, u32>, th: &Theme) -> Table<'a> {
    let ranked = !ranks.is_empty();
    let mut shared: BTreeMap<u32, usize> = BTreeMap::new();
    for r in ranks.values() {
        *shared.entry(*r).or_default() += 1;
    }
    let rows = s.cores.iter().map(move |c| {
        let style = if c.in_test {
            th.fg(th.accent)
        } else {
            th.fg(th.text)
        };
        let mut note = Vec::new();
        if c.in_test {
            note.push("under test".to_owned());
        }
        if c.provisional && c.phase != "excluded" {
            note.push("provisional".into());
        }
        if c.crash_count > 0 {
            note.push(format!(
                "{} crash{}",
                c.crash_count,
                if c.crash_count == 1 { "" } else { "es" }
            ));
        }
        if c.contradicted.is_some() {
            note.push("not final: a later test failed it".into());
        }
        if let Some(n) = &c.note {
            note.push(clean(n));
        }
        let mut cells = vec![Cell::from(format!("{:>4}", c.core))];
        if ranked {
            cells.push(match ranks.get(&c.core) {
                Some(&r) => Cell::from(span(
                    format!(
                        "{:<4}",
                        format!(
                            "#{r}{}",
                            if shared.get(&r).is_some_and(|n| *n > 1) {
                                "="
                            } else {
                                ""
                            }
                        )
                    ),
                    if r == 1 {
                        th.fg(th.accent)
                    } else {
                        th.fg(th.dim)
                    },
                )),
                None => Cell::from(format!("{:>4}", "-")),
            });
        }
        cells.extend([
            Cell::from(format!("{:>4}", co_text(c.current))),
            Cell::from(format!("{:>4}", co_or_dash(c.best))),
            Cell::from(phase_name(&c.phase)),
            Cell::from(span(note.join(", "), th.fg(th.dim))),
        ]);
        Row::new(cells).style(style)
    });
    let mut widths = vec![Constraint::Length(4)];
    let mut header = vec!["Core"];
    if ranked {
        widths.push(Constraint::Length(4));
        header.push("Rank");
    }
    widths.extend([
        Constraint::Length(4),
        Constraint::Length(4),
        Constraint::Length(14),
        Constraint::Fill(1),
    ]);
    header.extend([" Now", "Best", "Phase", ""]);
    Table::new(rows, widths)
        .header(Row::new(header).style(th.fg(th.faint)))
        .column_spacing(2)
}

/// The pairing block beside the QR: where to type the code, the code, who is paired.
fn pairing_lines(app: &App, th: &Theme, width: usize) -> Vec<Line<'static>> {
    let Some(p) = &app.pairing else {
        return vec![Line::from(span(
            "The pairing code is shown at the machine only (local socket).",
            th.fg(th.faint),
        ))];
    };
    let mut out = Vec::new();
    let mut push = |text: String, style: Style| {
        out.extend(
            wrap(&text, width, 0)
                .into_iter()
                .map(|l| Line::from(span(l, style))),
        );
    };
    push("Pair a phone: scan the code, or open".into(), th.fg(th.dim));
    push(
        format!(
            "{} and type",
            p.address.as_deref().unwrap_or("(no network address yet)")
        ),
        th.fg(th.dim),
    );
    out.push(Line::from(span(
        format!("  {}", clean(&p.code)),
        th.fg(th.accent),
    )));
    let mut push = |text: String, style: Style| {
        out.extend(
            wrap(&text, width, 0)
                .into_iter()
                .map(|l| Line::from(span(l, style))),
        );
    };
    if let Some(problem) = &p.problem {
        push(problem.clone(), th.fg(th.warn));
    } else if p.devices.is_empty() {
        push("No device is paired yet.".into(), th.fg(th.faint));
    } else {
        let now = app.status.as_ref().map_or(0, |s| s.at);
        let list: Vec<String> = p
            .devices
            .iter()
            .map(|d| {
                format!(
                    "{} ({})",
                    d.name.chars().take(20).collect::<String>(),
                    ago(d.last_seen_at, now)
                )
            })
            .collect();
        push(
            format!(
                "Paired ({} of {}, last seen): {}",
                p.devices.len(),
                p.max_devices,
                list.join(", ")
            ),
            th.fg(th.faint),
        );
    }
    out
}

fn ago(at: Option<u64>, now: u64) -> String {
    let Some(at) = at else {
        return "never".into();
    };
    let min = now.saturating_sub(at) / 60_000;
    match min {
        0 => "now".into(),
        1..=59 => format!("{min} min"),
        60..=2879 => format!("{} h", min / 60),
        _ => format!("{} d", min / 1440),
    }
}

fn height(lines: &[Line<'_>]) -> u16 {
    u16::try_from(lines.len()).unwrap_or(u16::MAX)
}

fn draw_status(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let Some(s) = &app.status else {
        return;
    };
    let qr = if app.show_qr() {
        app.pairing
            .as_ref()
            .and_then(|p| p.url.as_deref())
            .map(qr::rows)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let qr_w = u16::try_from(qr.first().map_or(0, |l| l.chars().count())).unwrap_or(0);
    let qr_h = height(&qr.iter().map(|_| Line::default()).collect::<Vec<_>>());
    let wide = area.width >= 120;

    if wide {
        // Status and telemetry left; pairing and cores right.
        // Room for the pairing text beside the QR when the left keeps 60 columns.
        let beside = if qr.is_empty() { 0 } else { qr_w + 2 + 40 };
        let right_w = (area.width * 45 / 100)
            .max(beside.min(area.width.saturating_sub(62)))
            .max(qr_w + 2);
        let left = Rect::new(area.x, area.y, area.width - right_w - 2, area.height);
        let right = Rect::new(area.x + left.width + 2, area.y, right_w, area.height);
        let lines = status_lines(app, s, th, usize::from(left.width));
        let h = height(&lines).min(left.height);
        f.render_widget(
            Paragraph::new(lines),
            Rect::new(left.x, left.y, left.width, h),
        );
        // The graphs as tall as the room under the status allows.
        let room = left.height.saturating_sub(h + 1);
        let graph_h = graph_rows(room);
        let tel = Rect::new(
            left.x,
            left.y + h + 1,
            left.width,
            room.min(telemetry_height(graph_h)),
        );
        draw_telemetry(f, app, s, th, tel, graph_h);
        let mut y = right.y;
        if app.show_qr() {
            let mut lines: Vec<Line<'static>> = qr
                .iter()
                .map(|l| Line::from(span(l.clone(), th.fg(th.text))))
                .collect();
            let beside = right.width.saturating_sub(qr_w + 2);
            if qr.is_empty() || beside < 36 {
                lines.extend(pairing_lines(app, th, usize::from(right.width)));
            } else {
                let text = pairing_lines(app, th, usize::from(beside));
                // The text beside the code, at its middle.
                let off = (lines.len().saturating_sub(text.len())) / 2;
                for (i, t) in text.into_iter().enumerate() {
                    if let Some(l) = lines.get_mut(off + i) {
                        l.spans.push(span("  ", th.fg(th.faint)));
                        l.spans.extend(t.spans);
                    }
                }
            }
            let h = height(&lines).min(right.height);
            f.render_widget(Paragraph::new(lines), Rect::new(right.x, y, right.width, h));
            y += h + 1;
        }
        if y < right.y + right.height && !s.cores.is_empty() {
            let r = Rect::new(right.x, y, right.width, right.y + right.height - y);
            if usize::from(r.height) > s.cores.len() {
                f.render_widget(cores_table(s, &app.ranks(), th), r);
            } else {
                f.render_widget(
                    Paragraph::new(cores_grid(
                        s,
                        th,
                        usize::from(r.width),
                        usize::from(r.height),
                    )),
                    r,
                );
            }
        }
        return;
    }

    // Narrow: the QR at the left; status, pairing, telemetry and cores stacked beside it
    // (or the whole width without the QR).
    let (left_w, text_x) = if app.show_qr() && !qr.is_empty() {
        (qr_w, qr_w + 2)
    } else {
        (0, 0)
    };
    if left_w > 0 {
        let qr_lines: Vec<Line<'static>> = qr
            .iter()
            .map(|l| Line::from(span(l.clone(), th.fg(th.text))))
            .collect();
        f.render_widget(
            Paragraph::new(qr_lines),
            Rect::new(area.x, area.y, left_w, qr_h.min(area.height)),
        );
    }
    let col = Rect::new(area.x + text_x, area.y, area.width - text_x, area.height);
    let w = usize::from(col.width);
    // The QR is there to pair a phone: its text first, so long reasons cannot push it off.
    let mut lines = Vec::new();
    if app.show_qr() {
        lines.extend(pairing_lines(app, th, w));
        lines.push(Line::default());
    }
    lines.extend(status_lines(app, s, th, w));
    let bottom = col.y + col.height;
    let lines_h = height(&lines).min(col.height);
    f.render_widget(
        Paragraph::new(lines),
        Rect::new(col.x, col.y, col.width, lines_h),
    );
    let mut y = col.y + lines_h + 1;
    // A line per metric where space is tight (80x25); graphs 2 rows tall where they fit,
    // the rest left to the cores.
    let graph_h = if area.height < 40 {
        1
    } else {
        graph_rows(bottom.saturating_sub(y)).min(2)
    };
    let tel_h = telemetry_height(graph_h);
    if y + tel_h <= bottom {
        draw_telemetry(
            f,
            app,
            s,
            th,
            Rect::new(col.x, y, col.width, tel_h),
            graph_h,
        );
        y += tel_h + 1;
    }
    if s.cores.is_empty() || y + 1 >= bottom {
        return;
    }
    let r = Rect::new(col.x, y, col.width, bottom - y);
    if usize::from(r.height) > s.cores.len() {
        f.render_widget(cores_table(s, &app.ranks(), th), r);
    } else {
        f.render_widget(
            Paragraph::new(cores_grid(
                s,
                th,
                usize::from(r.width),
                usize::from(r.height),
            )),
            r,
        );
    }
}

// ---------------------------------------------------------------------------------------
// 2 Session

fn draw_session(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let Some(s) = &app.status else {
        return;
    };
    let w = usize::from(area.width.min(100));
    let mut lines: Vec<Line<'static>> = Vec::new();
    let status = s.session.as_ref().map_or("", |x| x.status.as_str());
    match &s.session {
        Some(sess) => {
            lines.extend(row(
                th,
                "Session",
                &format!("#{}  {}", sess.id, session_text(sess)),
                th.fg(th.text),
                w,
            ));
            lines.extend(row(
                th,
                "Started",
                &format!("{} UTC", date_time(sess.created_at)),
                th.fg(th.dim),
                w,
            ));
            if let Some(r) = sess.reason.as_ref().or(sess.status_reason.as_ref()) {
                lines.extend(row(th, "Reason", r, th.fg(th.warn), w));
            }
        }
        None => lines.extend(row(th, "Session", "none yet", th.fg(th.dim), w)),
    }
    if let Some(r) = &s.daemon.reason {
        lines.extend(row(th, "Daemon", r, th.fg(th.warn), w));
    }
    lines.push(Line::default());
    let active = app.session_active();
    let checking = s.check.as_ref().is_some_and(Check::running);
    let entries = [
        (
            "S",
            "Start a session with the saved settings (asks twice)",
            app.can_start(),
        ),
        (
            "P",
            "Pause: the running test stops, offsets back to stock",
            status == "running",
        ),
        (
            "R",
            "Resume (asks twice)",
            matches!(status, "paused" | "quarantined"),
        ),
        ("X", "Stop the session for good (asks twice)", active),
        (
            "O",
            if s.session.as_ref().is_some_and(|x| x.poweroff_when_done) {
                "Power off when done: on (O switches it off)"
            } else {
                "Power off when done: off (O switches it on)"
            },
            active,
        ),
        (
            "C",
            "Check performance again: tuned benchmark and clock check (asks twice)",
            status == "completed" && !checking,
        ),
    ];
    // Offered only when the firmware supports it.
    let firmware = app.firmware_setup().then_some((
        "B",
        "Restart into BIOS: the machine restarts and opens its firmware setup (asks twice)",
        true,
    ));
    for (key, text, on) in entries.into_iter().chain(firmware) {
        let (ks, ts) = if on {
            (th.fg(th.accent), th.fg(th.text))
        } else {
            (th.fg(th.faint), th.fg(th.faint))
        };
        let wrapped = wrap(text, w.saturating_sub(5), 0);
        for (i, l) in wrapped.into_iter().enumerate() {
            let k = if i == 0 {
                format!("  {key}  ")
            } else {
                "     ".into()
            };
            lines.push(Line::from(vec![span(k, ks), span(l, ts)]));
        }
    }
    if checking {
        lines.push(Line::default());
        lines.extend(row(
            th,
            "",
            "A test run is under way: stop it first (3 Run a test, X).",
            th.fg(th.warn),
            w,
        ));
    }
    if let Some(cfg) = app.config.as_ref().and_then(|c| c.config.as_ref()) {
        lines.push(Line::default());
        lines.push(Line::from(span(
            "Saved settings for the next session (the web UI changes them)",
            th.fg(th.faint),
        )));
        lines.extend(
            wrap(&config_summary(cfg), w, 0)
                .into_iter()
                .map(|l| Line::from(span(l, th.fg(th.dim)))),
        );
    }
    f.render_widget(Paragraph::new(lines), area);
}

fn config_summary(cfg: &Value) -> String {
    let n = |k: &str| cfg.get(k).and_then(Value::as_i64);
    let b = |k: &str| cfg.get(k).and_then(Value::as_bool);
    let on = |v: Option<bool>| match v {
        Some(true) => "on",
        Some(false) => "off",
        None => "?",
    };
    let cores = match cfg.get("cores_to_test").and_then(Value::as_array) {
        Some(list) => {
            let c: Vec<u32> = list
                .iter()
                .filter_map(Value::as_u64)
                .filter_map(|v| u32::try_from(v).ok())
                .collect();
            format!("cores {}", cores_text(&c))
        }
        None => "every core".into(),
    };
    let backend = cfg.get("backend").and_then(Value::as_str).unwrap_or("?");
    format!(
        "{cores}, search down to {}, {backend}, stock check {}, validation {}, benchmark {}.",
        n("max_offset").map_or_else(|| "?".into(), |v| v.to_string()),
        on(b("preflight")),
        on(b("auto_validate")),
        on(b("benchmark")),
    )
}

// ---------------------------------------------------------------------------------------
// 3 Run a test

fn choice(th: &Theme, items: &[String], chosen: usize, focus: bool) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let text = if i == chosen {
            format!("[{it}]")
        } else {
            format!(" {it} ")
        };
        let style = match (i == chosen, focus) {
            (true, true) => Style::new().fg(th.accent).bg(th.sel),
            (true, false) => th.fg(th.accent),
            (false, _) => th.fg(th.dim),
        };
        out.push(span(text, style));
        out.push(span(" ", th.fg(th.dim)));
    }
    out
}

fn form_lines(app: &App, th: &Theme, width: usize) -> Vec<Line<'static>> {
    let f: &CheckForm = &app.form;
    let cores = app.cores();
    let values = app.preset_values(&cores);
    let mut out = Vec::new();
    for field in Field::ALL {
        let focus = f.field == field;
        let applies = f.applies(field);
        let marker = if focus { "\u{25BA} " } else { "  " };
        let label_style = if !applies {
            th.fg(th.faint)
        } else if focus {
            th.fg(th.accent)
        } else {
            th.fg(th.dim)
        };
        let mut spans = vec![span(format!("{marker}{:<13}", field.label()), label_style)];
        let strs = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        match field {
            Field::Cores => {
                for (i, c) in cores.iter().enumerate() {
                    let on = f.selected.contains(c);
                    let text = if on {
                        format!("[{c}]")
                    } else {
                        format!(" {c} ")
                    };
                    let mut style = if on {
                        th.fg(th.accent)
                    } else {
                        th.fg(th.faint)
                    };
                    if focus && i == f.core_cursor {
                        style = style.bg(th.sel);
                    }
                    spans.push(span(text, style));
                }
            }
            Field::Offsets => {
                let items: Vec<String> = Preset::ALL.iter().map(|p| p.label().to_owned()).collect();
                let i = Preset::ALL.iter().position(|p| *p == f.preset).unwrap_or(0);
                spans.extend(choice(th, &items, i, focus));
                let sheet = app
                    .results
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .and_then(|r| r.session_id)
                    .map_or_else(
                        || "the BIOS entry sheet".to_owned(),
                        |id| format!("session #{id}'s BIOS values"),
                    );
                let hint = match f.preset {
                    Preset::Sheet => sheet,
                    Preset::AsNow => "what each core holds now".into(),
                    Preset::Zero => "stock".into(),
                    Preset::Typed => "type them on Values".into(),
                };
                spans.push(span(format!(" {hint}"), th.fg(th.faint)));
            }
            Field::Values => {
                for (i, c) in cores.iter().enumerate() {
                    let editing = focus && i == f.value_cursor;
                    let v = match (&f.edit, editing) {
                        (Some(e), true) => format!("{e}_"),
                        _ => values
                            .get(c)
                            .copied()
                            .flatten()
                            .map_or_else(|| "-".into(), co_text),
                    };
                    let mut style = th.fg(if f.preset == Preset::Typed {
                        th.text
                    } else {
                        th.dim
                    });
                    if editing {
                        style = style.bg(th.sel);
                    }
                    spans.push(span(format!("{c}:"), th.fg(th.faint)));
                    spans.push(span(format!("{v:<4}"), style));
                    spans.push(span(" ", th.fg(th.faint)));
                }
                if values.values().any(Option::is_none) {
                    spans.push(span(" - keeps its value", th.fg(th.faint)));
                }
            }
            Field::Test => {
                let items: Vec<String> = BACKENDS.iter().map(|b| b.1.to_owned()).collect();
                spans.extend(choice(th, &items, f.backend, focus));
            }
            Field::Instructions if applies => {
                let items: Vec<String> = MODES
                    .iter()
                    .map(|m| m.to_uppercase().replace("AVX512", "AVX-512"))
                    .collect();
                spans.extend(choice(th, &items, f.mode, focus));
            }
            Field::Fft if applies => {
                let items: Vec<String> = FFTS.iter().map(|m| m.replace('_', " ")).collect();
                spans.extend(choice(th, &items, f.fft, focus));
            }
            Field::Shape if applies => {
                let shapes = f.shapes();
                let items: Vec<String> = shapes.iter().map(|&i| SHAPES[i].to_owned()).collect();
                let i = shapes.iter().position(|s| *s == f.shape).unwrap_or(0);
                spans.extend(choice(th, &items, i, focus));
            }
            Field::Mode if applies => {
                spans.extend(choice(
                    th,
                    &strs(&["each alone", "together"]),
                    usize::from(f.together),
                    focus,
                ));
            }
            Field::Others if applies => {
                spans.extend(choice(
                    th,
                    &strs(&["at their start values", "at their offsets"]),
                    usize::from(f.keep_others),
                    focus,
                ));
            }
            Field::Minutes if applies => {
                let v = match (&f.edit, focus) {
                    (Some(e), true) => format!("{e}_"),
                    _ => f.minutes.to_string(),
                };
                let style = if focus {
                    Style::new().fg(th.text).bg(th.sel)
                } else {
                    th.fg(th.text)
                };
                spans.push(span(format!(" {v} "), style));
                let n = if f.together {
                    1.0
                } else {
                    f.selected.len().max(1) as f64
                };
                let per = if f.together { "in all" } else { "per core" };
                let total = |m: u32| duration(f64::from(m) * n * 60.0);
                if f.until_pass() {
                    // Two parts, so a narrow screen wraps between them.
                    let (cap, exact) = app.pass_cap_minutes();
                    let about = if exact { "" } else { "about " };
                    spans.push(span(
                        format!(" at least, at most {about}{cap} min {per};"),
                        th.fg(th.faint),
                    ));
                    spans.push(span(
                        format!(" {} to {} in all", total(f.minutes), total(cap)),
                        th.fg(th.faint),
                    ));
                } else {
                    spans.push(span(
                        format!(" {per}, {} in all", total(f.minutes)),
                        th.fg(th.faint),
                    ));
                }
            }
            Field::PerSize if applies => {
                let items: Vec<String> =
                    TORTURE_MINUTES.iter().map(|m| format!("{m} min")).collect();
                spans.extend(choice(th, &items, f.torture, focus));
                spans.push(span("  on each FFT size before the next", th.fg(th.faint)));
            }
            Field::Pin if applies => {
                let v = match (&f.edit, focus) {
                    (Some(e), true) => format!("{e}_K"),
                    _ => f
                        .pin_k
                        .map_or_else(|| "every size".to_owned(), |k| format!("{k}K")),
                };
                let style = if focus {
                    Style::new().fg(th.text).bg(th.sel)
                } else {
                    th.fg(th.text)
                };
                spans.push(span(format!(" {v} "), style));
                let seen = app.fft_sizes_seen();
                let range = app
                    .fft_range()
                    .map_or_else(String::new, |(lo, hi)| format!(" ({lo}K to {hi}K)"));
                spans.push(span(
                    if f.pin_k.is_some() {
                        "  only this size, the whole time".to_owned()
                    } else if seen.is_empty() {
                        format!("  of the range; digits type one size in K{range}")
                    } else {
                        format!(
                            "  of the range; \u{2190}\u{2192} sizes seen here, digits any{range}"
                        )
                    },
                    th.fg(th.faint),
                ));
            }
            Field::Length if applies => {
                spans.extend(choice(
                    th,
                    &strs(&["the minutes", "one full pass"]),
                    usize::from(f.full_pass),
                    focus,
                ));
                let pass = app
                    .pass_nominal_minutes()
                    .map_or_else(String::new, |m| format!(" (about {m:.0} min)"));
                spans.push(span(
                    if !f.full_pass {
                        "  exactly the minutes below".to_owned()
                    } else if f.mprime() {
                        format!("  until every FFT size of the range ran once{pass}")
                    } else {
                        format!("  until every y-cruncher test ran once{pass}")
                    },
                    th.fg(th.faint),
                ));
            }
            Field::Plan if applies => {
                spans.extend(choice(
                    th,
                    &strs(&["high performance", "balanced"]),
                    usize::from(!f.high_performance),
                    focus,
                ));
                spans.push(span(
                    if f.high_performance {
                        "  as Windows' plan: every core at its highest clock"
                    } else {
                        "  clocks ramp up with the load"
                    },
                    th.fg(th.faint),
                ));
            }
            Field::Run => {
                spans.clear();
                let style = if focus {
                    Style::new().fg(th.accent).bg(th.sel)
                } else {
                    th.fg(th.accent)
                };
                spans.push(span(marker, label_style));
                spans.push(span(" Run the test ", style));
                spans.push(span("  Enter twice; X stops a run", th.fg(th.faint)));
            }
            Field::Instructions | Field::Fft | Field::Pin => {
                spans.push(span("mprime only", th.fg(th.faint)));
            }
            Field::PerSize => spans.push(span(
                if f.mprime() {
                    "one FFT size: it runs the whole time"
                } else {
                    "mprime only"
                },
                th.fg(th.faint),
            )),
            Field::Shape => spans.push(span(
                if f.bench() {
                    "not for the benchmark"
                } else {
                    "not for memory"
                },
                th.fg(th.faint),
            )),
            Field::Mode => spans.push(span("each alone (benchmark)", th.fg(th.faint))),
            Field::Minutes => spans.push(span("as long as the tuner's benchmark", th.fg(th.faint))),
            Field::Plan => spans.push(span(
                "balanced, as the stock benchmark ran",
                th.fg(th.faint),
            )),
            Field::Others => spans.push(span("at their offsets (together)", th.fg(th.faint))),
            Field::Length => spans.push(span(
                if f.mprime() && f.pin_k.is_some() {
                    "the minutes (one FFT size has no full pass)"
                } else {
                    "the minutes (one full pass: Prime95, y-cruncher; sustained)"
                },
                th.fg(th.faint),
            )),
        }
        // Long rows (16 cores) wrap under the label.
        let mut line_w = 0;
        let mut cur: Vec<Span<'static>> = Vec::new();
        for sp in spans {
            let w = sp.content.chars().count();
            if line_w + w > width && line_w > 15 {
                out.push(Line::from(std::mem::take(&mut cur)));
                cur.push(span(" ".repeat(15), th.fg(th.faint)));
                line_w = 15;
            }
            line_w += w;
            cur.push(sp);
        }
        out.push(Line::from(cur));
    }
    out
}

/// How an ended run went, in plain words before any step: `not finished: core 0 could
/// not be tested`, `failed: cores 3,6`. A run that is not a pass never reads like one.
fn outcome_text(c: &Check) -> String {
    let cores_in = |state: &str| {
        let mut cores: Vec<u32> = c
            .steps
            .iter()
            .filter(|s| s.state == state)
            .flat_map(|s| {
                if s.failed_cores.is_empty() {
                    s.core.into_iter().collect()
                } else {
                    s.failed_cores.clone()
                }
            })
            .collect();
        cores.sort_unstable();
        cores.dedup();
        cores
    };
    let named = |cores: &[u32]| {
        format!(
            "core{} {}",
            if cores.len() > 1 { "s" } else { "" },
            cores_text(cores)
        )
    };
    if let Some(v) = c.shaper_verdict() {
        return match v {
            "works" => "works on this CPU".to_owned(),
            "no_effect" => "no effect on this CPU".to_owned(),
            "unclear" => "effect unclear".to_owned(),
            "unmeasurable" => "Vcore could not be measured".to_owned(),
            "refused" => "refused by the firmware (keep it on Auto in the BIOS)".to_owned(),
            other => other.replace('_', " "),
        };
    }
    if c.restore_only() {
        // Every step ran; the cores could not all be set back: the reason says which.
        return c.reason.as_deref().map_or_else(
            || "not finished".to_owned(),
            |r| clean(r).trim_end_matches('.').to_owned(),
        );
    }
    match c.state.as_str() {
        "passed" => "passed".to_owned(),
        "failed" => match cores_in("failed") {
            k if k.is_empty() => "failed".to_owned(),
            k => format!("failed: {}", named(&k)),
        },
        "crashed" => "ended: the machine crashed".to_owned(),
        "stopped" => "stopped before the end, not a pass".to_owned(),
        "error" => match cores_in("error") {
            k if !k.is_empty() => format!("not finished: {} could not be tested", named(&k)),
            _ => "not finished: the cores together could not be tested".to_owned(),
        },
        other => other.replace('_', " "),
    }
}

/// An ended run's state in a word or two, for the history table (a Curve Shaper check
/// that passed: its verdict).
fn outcome_word(c: &Check) -> String {
    match (c.shaper_verdict(), c.state.as_str()) {
        (Some("unmeasurable"), _) => "not measured".to_owned(),
        (Some(v), _) => v.replace('_', " "),
        (None, "error") => "not finished".to_owned(),
        (None, other) => other.replace('_', " "),
    }
}

/// How an ended run reads in colour: a Curve Shaper check by its verdict.
fn outcome_style(c: &Check, th: &Theme) -> Style {
    match c.shaper_verdict() {
        Some("works") => th.fg(th.accent),
        Some("no_effect") => th.fg(th.text),
        Some(_) => th.fg(th.warn),
        None => run_style(&c.state, th),
    }
}

/// A run's or a step's state in colour: a pass in the accent, no result in the warning
/// colour, a failure in red.
fn run_style(state: &str, th: &Theme) -> Style {
    match state {
        "running" | "passed" => th.fg(th.accent),
        "failed" | "crashed" => th.fg(th.bad),
        _ => th.fg(th.warn),
    }
}

fn run_lines(c: &Check, s: Option<&Status>, th: &Theme, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let head_style = outcome_style(c, th);
    let name = if c.recheck() {
        "Recheck"
    } else if c.shaper() {
        "Curve Shaper check"
    } else {
        "Test run"
    };
    let head = if c.running() {
        // A recheck adds its last steps later; a full pass takes as long as it takes.
        let at_least = if (c.recheck()
            && c.steps
                .iter()
                .all(|s| matches!(s.role.as_deref(), Some("alone" | "full_pass"))))
            || c.until_pass()
        {
            "at least "
        } else {
            ""
        };
        format!(
            "{name} #{} running, {at_least}{} left in all",
            c.id,
            duration(c.left_s(s.and_then(|s| s.test.as_ref())))
        )
    } else {
        let sep = if c.shaper() || c.restore_only() {
            ":"
        } else {
            ""
        };
        format!("{name} #{}{sep} {}", c.id, outcome_text(c))
    };
    out.push(Line::from(span(head, head_style)));
    let first = c
        .steps
        .iter()
        .find(|st| st.role.as_deref() == Some("full_pass"));
    let what = if c.recheck() {
        let pass = first.map_or_else(String::new, |st| {
            format!(
                "{} until one full pass, then ",
                st.workload
                    .as_ref()
                    .map_or_else(|| "Prime95".to_owned(), load_name)
            )
        });
        format!(
            "The session's values on cores {}: each alone under {pass}zencurve's load for {} min, then the best cores together and all together, or Prime95 on a core that fails",
            cores_text(&c.cores),
            c.minutes
        )
    } else if c.shaper() {
        format!(
            "Core {} alone under Prime95 SSE at a capped clock, three steps: the Curve Shaper at 0, Curve Optimizer +10, the Curve Shaper +10",
            cores_text(&c.cores)
        )
    } else if c.bench() {
        format!(
            "Cores {} each alone, the tuner's single-core benchmark",
            cores_text(&c.cores)
        )
    } else {
        format!(
            "Cores {} {}, {}, {}{}",
            cores_text(&c.cores),
            if c.mode == "together" {
                "together"
            } else {
                "each alone"
            },
            workload_text(&c.workload),
            if c.until_pass() {
                format!("one full pass, at least {} min", c.minutes)
            } else {
                format!("{} min", c.minutes)
            },
            if c.mode == "together" { "" } else { " each" }
        )
    };
    let what = format!("{what}; power plan {}", c.plan_text());
    out.extend(row(th, "", &what, th.fg(th.dim), width));
    // A run that ended only because the cores could not be set back has its reason as head.
    if let Some(r) = c.reason.as_ref().filter(|_| !c.restore_only()) {
        out.extend(row(th, "", r, head_style, width));
    }
    // The Curve Shaper check: its three steps on one core, each with its Vcore.
    if c.shaper() {
        for st in &c.steps {
            let what = match st.role.as_deref() {
                Some("baseline") => "Curve Shaper at 0",
                Some("reference") => "Curve Optimizer +10",
                Some("shaper") => "Curve Shaper +10",
                _ => "Step",
            };
            let mut words = st.state.replace('_', " ");
            if let Some(v) = st.vcore_v {
                words.push_str(&format!(", Vcore {v:.3} V"));
            }
            let style = match st.state.as_str() {
                "failed" | "crashed" | "error" => run_style(&st.state, th),
                _ => th.fg(th.dim),
            };
            out.extend(row(th, "", &format!("{what}: {words}"), style, width));
        }
    }
    // How each core did, in words; one without a result or with a failure in colour.
    let per_core = if c.shaper() { Vec::new() } else { c.per_core() };
    for (core, words) in per_core {
        let value =
            c.co.get(&core.to_string())
                .map_or_else(String::new, |v| format!(" at {}", co_text(*v)));
        let bad = [c.full_pass(core), c.alone(core)]
            .into_iter()
            .flatten()
            .map(|st| st.state.as_str())
            .find(|st| matches!(*st, "failed" | "crashed" | "error"));
        let style = bad.map_or_else(|| th.fg(th.dim), |st| run_style(st, th));
        out.extend(row(
            th,
            "",
            &format!("Core {core}{value}: {words}"),
            style,
            width,
        ));
    }
    // A recheck that ended before the cores ran together (not for a core that failed
    // alone: its Prime95 control replaces them) says so: passes alone are no pass.
    if c.recheck()
        && !c.running()
        && !c.steps.iter().any(|st| {
            matches!(st.role.as_deref(), Some("together" | "control")) || st.core.is_none()
        })
    {
        out.extend(row(
            th,
            "",
            "All cores together: not run. The recheck ended before it, so it is not a pass.",
            th.fg(th.warn),
            width,
        ));
    }
    if let Some(p) = c.pair() {
        let cores = p
            .cores
            .as_deref()
            .map_or_else(String::new, |k| format!(" (cores {})", cores_text(k)));
        out.extend(row(
            th,
            "",
            &format!("Best cores together{cores}: {}", p.state.replace('_', " ")),
            th.fg(th.dim),
            width,
        ));
    }
    for st in c.steps.iter().filter(|st| st.message.is_some()) {
        let who = if st.role.as_deref() == Some("pair") {
            "Best cores together".to_owned()
        } else {
            st.core
                .map_or_else(|| "All".to_owned(), |k| format!("Core {k}"))
        };
        out.extend(row(
            th,
            "",
            &format!("{who}: {}", st.message.as_deref().unwrap_or("")),
            th.fg(th.faint),
            width,
        ));
    }
    out
}

fn history_table<'a>(checks: &'a [Check], th: &Theme) -> Table<'a> {
    let rows = checks.iter().map(|c| {
        let style = match c.state.as_str() {
            "passed" if c.shaper_verdict().is_none() => th.fg(th.text),
            _ => outcome_style(c, th),
        };
        Row::new(vec![
            Cell::from(format!("#{}", c.id)),
            Cell::from(date_time(c.started_at)),
            Cell::from(format!(
                "{} {}",
                cores_text(&c.cores),
                if c.mode == "together" { "tog." } else { "each" }
            )),
            Cell::from(if c.recheck() {
                "recheck of the session's values".to_owned()
            } else if c.shaper() {
                "Curve Shaper check".to_owned()
            } else {
                workload_text(&c.workload)
            }),
            Cell::from(if c.bench() {
                "  -".to_owned()
            } else {
                format!("{:>3}", c.minutes)
            }),
            Cell::from(if c.plan_text() == "balanced" {
                "balanced"
            } else {
                "high perf"
            }),
            Cell::from(span(outcome_word(c), style)),
            Cell::from(span(
                clean(c.reason.as_deref().unwrap_or("")),
                th.fg(th.faint),
            )),
        ])
        .style(th.fg(th.dim))
    });
    Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(24),
            Constraint::Length(3),
            Constraint::Length(9),
            Constraint::Length(12),
            Constraint::Fill(1),
        ],
    )
    .header(
        Row::new(vec![
            "Run",
            "Started UTC",
            "Cores",
            "Test",
            "Min",
            "Plan",
            "Outcome",
            "",
        ])
        .style(th.fg(th.faint)),
    )
    .column_spacing(1)
}

fn draw_test(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let checks = match &app.checks {
        Some(Err(e)) if e.missing() => {
            let lines = wrap(
                "This daemon has no test runner (it is older than this console). Everything else works; update the stick to run tests from here.",
                usize::from(area.width),
                0,
            );
            f.render_widget(
                Paragraph::new(
                    lines
                        .into_iter()
                        .map(|l| Line::from(span(l, th.fg(th.warn))))
                        .collect::<Vec<_>>(),
                ),
                area,
            );
            return;
        }
        Some(Ok(c)) => Some(c),
        Some(Err(_)) | None => None,
    };
    let wide = area.width >= 150;
    let form_w = if wide {
        96.min(area.width / 2 + 10)
    } else {
        area.width
    };
    let form = form_lines(app, th, usize::from(form_w));
    let form_h = height(&form).min(area.height);
    f.render_widget(
        Paragraph::new(form),
        Rect::new(area.x, area.y, form_w, form_h),
    );
    let (rx, ry, rw) = if wide {
        (area.x + form_w + 3, area.y, area.width - form_w - 3)
    } else {
        (area.x, area.y + form_h + 1, area.width)
    };
    if ry >= area.y + area.height {
        return;
    }
    let mut rh = area.y + area.height - ry;
    let mut y = ry;
    let newest = app
        .status
        .as_ref()
        .and_then(|s| s.check.clone())
        .or_else(|| checks.and_then(|c| c.checks.first().cloned()));
    if let Some(c) = &newest {
        let lines = run_lines(c, app.status.as_ref(), th, usize::from(rw));
        let h = height(&lines).min(rh);
        f.render_widget(Paragraph::new(lines), Rect::new(rx, y, rw, h));
        y += h + 1;
        rh = rh.saturating_sub(h + 1);
    }
    match checks {
        Some(c) if !c.checks.is_empty() && rh > 2 => {
            f.render_widget(history_table(&c.checks, th), Rect::new(rx, y, rw, rh));
        }
        Some(_) if newest.is_none() && rh > 0 => {
            f.render_widget(
                Paragraph::new(span("No test run yet.", th.fg(th.faint))),
                Rect::new(rx, y, rw, 1),
            );
        }
        Some(_) | None => {}
    }
}

// ---------------------------------------------------------------------------------------
// 4 Results

/// A length in words: `about 3 h 20 min`, `about 45 min`.
fn about(s: f64) -> String {
    let m = (s.max(0.0) / 60.0).round() as u64;
    match (m / 60, m % 60) {
        (0, m) => format!("about {m} min"),
        (h, 0) => format!("about {h} h"),
        (h, m) => format!("about {h} h {m} min"),
    }
}

/// Why a sheet value is not final: `Not final: a later test failed core 7 at -30
/// (Prime95 AVX2 large, Dec 18 07:45, at FFT 5600K).`
fn contradiction_text(core: u32, c: &Contradiction) -> String {
    let mut what = vec![clean(&c.workload_label), format!("{} UTC", date_time(c.at))];
    if let Some(u) = &c.unit {
        let label = c.workload_label.to_lowercase();
        what.push(if label.contains("prime95") || label.contains("mprime") {
            format!("at FFT {u}")
        } else {
            format!("in the {u} test")
        });
    }
    what.retain(|s| !s.is_empty());
    format!(
        "Not final: a later test failed core {core} at {} ({}).",
        co_text(c.offset),
        what.join(", ")
    )
}

fn perf_note(c: &crate::model::ResultCore) -> String {
    let mut note = Vec::new();
    if let Some(x) = &c.contradicted {
        note.push(format!("not final: failed test run #{}", x.run_id));
    }
    if c.phase == "excluded" {
        note.push("excluded".to_owned());
    } else if c.provisional {
        note.push("provisional".to_owned());
    }
    if let Some(p) = &c.perf {
        match (p.suspect, p.checked, p.recommended) {
            (_, _, Some(r)) => note.push(format!(
                "slows its clock deeper: {} recommended",
                co_text(r)
            )),
            (true, true, None) => note.push("re-run measured normally".into()),
            (true, false, None) => note.push("gains less than expected, not checked yet".into()),
            (false, _, None) => {}
        }
    }
    note.join(", ")
}

fn draw_results(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let w = usize::from(area.width);
    let r = match &app.results {
        None => return,
        Some(Err(Fail::Refused { status: 404, .. })) => {
            f.render_widget(
                Paragraph::new(span(
                    "No session yet: results appear once a session ran.",
                    th.fg(th.dim),
                )),
                area,
            );
            return;
        }
        Some(Err(e)) => {
            f.render_widget(
                Paragraph::new(span(clean(&e.to_string()), th.fg(th.bad))),
                area,
            );
            return;
        }
        Some(Ok(r)) => r,
    };
    let mut lines = Vec::new();
    let title = format!(
        "BIOS entry sheet, session #{}, margin {}",
        r.session_id.map_or_else(|| "?".into(), |i| i.to_string()),
        r.margin.map_or_else(|| "?".into(), |m| m.to_string())
    );
    lines.push(Line::from(span(title, th.fg(th.text))));
    // A value a later test run failed is never called final, whatever validation said.
    let contradicted = r.contradicted();
    let final_ = r.complete && contradicted.is_empty();
    // Validated but contradicted: the cores' "Not final" sentences are the headline.
    let headline = if final_ {
        "Final: every value passed validation. Enter the BIOS value per core in the BIOS's per-core Curve Optimizer menu."
    } else if r.complete {
        ""
    } else {
        "Provisional: the session has not passed validation yet. Do not enter these values in the BIOS."
    };
    if !headline.is_empty() {
        lines.extend(
            wrap(headline, w, 0)
                .into_iter()
                .map(|l| Line::from(span(l, th.fg(if final_ { th.accent } else { th.warn })))),
        );
    }
    for core in &contradicted {
        let text = r
            .cores
            .iter()
            .find(|c| c.core == *core)
            .and_then(|c| c.contradicted.as_ref())
            .map_or_else(
                || format!("Not final: a later test failed core {core} at its value."),
                |x| contradiction_text(*core, x),
            );
        lines.extend(
            wrap(&text, w, 0)
                .into_iter()
                .map(|l| Line::from(span(l, th.fg(th.warn)))),
        );
    }
    // The daemon offers validating again exactly where it names the time it takes.
    let estimate = app
        .status
        .as_ref()
        .and_then(|s| s.session.as_ref())
        .and_then(|s| s.validate_again_s);
    let them = if contradicted.len() == 1 {
        "it"
    } else {
        "them"
    };
    let again = match estimate {
        Some(s) if contradicted.is_empty() => Some(format!(
            "A (twice) validates these values again in a new session: every validation stage from each core's value, {}.",
            about(s)
        )),
        Some(s) => Some(format!(
            "Validate again before entering {them} in the BIOS: A (twice) runs every validation stage again from each core's value in a new session, {}.",
            about(s)
        )),
        None if !contradicted.is_empty() => Some(format!(
            "Validate again before entering {them} in the BIOS (A on this screen, once no session or test run is under way)."
        )),
        None => None,
    };
    if let Some(again) = again {
        let style = th.fg(if contradicted.is_empty() {
            th.faint
        } else {
            th.warn
        });
        lines.extend(
            wrap(&again, w, 0)
                .into_iter()
                .map(|l| Line::from(span(l, style))),
        );
    }
    let preset = app
        .checks
        .as_ref()
        .and_then(|c| c.as_ref().ok())
        .and_then(|c| c.presets.recheck.clone());
    let recheck = match preset {
        Some(p) => {
            let pass = match (p.full_pass_minutes, p.full_pass_cap_minutes) {
                (Some(lo), Some(hi)) => format!(
                    "Prime95 AVX2 large until one full pass ({lo} to {hi} min), then "
                ),
                _ => String::new(),
            };
            format!(
                "V (twice) rechecks the newest completed session's values as a test run: each core alone under {pass}zencurve's load for {} min, then all cores together for {} min, or Prime95 for {} min on a core that fails.",
                p.alone_minutes, p.together_minutes, p.control_minutes
            )
        }
        None => "V (twice) rechecks the newest completed session's values as a test run: each core alone under zencurve's load, then all cores together, or Prime95 on a core that fails.".to_owned(),
    };
    lines.extend(
        wrap(&recheck, w, 0)
            .into_iter()
            .map(|l| Line::from(span(l, th.fg(th.faint)))),
    );
    let top = height(&lines) + 1;
    f.render_widget(
        Paragraph::new(lines),
        Rect::new(area.x, area.y, area.width, top.min(area.height)),
    );
    let rows = r.cores.iter().map(|c| {
        let gain = c
            .perf
            .as_ref()
            .and_then(|p| p.gain_mhz)
            .map_or_else(String::new, |g| format!("{g:+.0} MHz"));
        let expected = c
            .perf
            .as_ref()
            .and_then(|p| p.expected_mhz)
            .map_or_else(String::new, |g| format!("{g:.0}"));
        let style = if c.contradicted.is_some() || c.perf.as_ref().is_some_and(|p| p.suspect) {
            th.fg(th.warn)
        } else {
            th.fg(th.text)
        };
        Row::new(vec![
            Cell::from(format!("{:>4}", c.core)),
            Cell::from(span(
                format!("{:>5}", co_or_dash(c.recommended_bios)),
                th.fg(th.accent),
            )),
            Cell::from(format!("{:>9}", co_or_dash(c.validated))),
            Cell::from(format!("{gain:>9}")),
            Cell::from(format!("{expected:>8}")),
            Cell::from(span(perf_note(c), th.fg(th.dim))),
        ])
        .style(style)
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Fill(1),
        ],
    )
    .header(
        Row::new(vec![
            "Core",
            " BIOS",
            "Validated",
            "Gain 1C",
            "Expected",
            "",
        ])
        .style(th.fg(th.faint)),
    )
    .column_spacing(2);
    let table_h =
        (u16::try_from(r.cores.len()).unwrap_or(0) + 1).min(area.height.saturating_sub(top));
    f.render_widget(
        table,
        Rect::new(area.x, area.y + top, area.width.min(110), table_h),
    );
    let y = area.y + top + table_h + 1;
    if y >= area.y + area.height {
        return;
    }
    // Each core's note (the daemon's sentence) under the table, then the performance;
    // a contradicted core first with the failing tool's own words.
    let mut below: Vec<Line<'static>> = Vec::new();
    for c in &r.cores {
        if let Some(x) = &c.contradicted
            && let Some(m) = &x.message
        {
            below.extend(row(
                th,
                "",
                &format!("Core {}, test run #{}: {m}", c.core, x.run_id),
                th.fg(th.warn),
                w,
            ));
        }
        if let Some(n) = &c.note {
            below.extend(row(
                th,
                "",
                &format!("Core {}: {n}", c.core),
                th.fg(th.dim),
                w,
            ));
        }
    }
    if !below.is_empty() {
        below.push(Line::default());
    }
    below.extend(performance_lines(app, th, w));
    f.render_widget(
        Paragraph::new(below),
        Rect::new(area.x, y, area.width, area.y + area.height - y),
    );
}

/// The performance section in short: all-core and single-core stock vs tuned, and the
/// cores whose clock was checked.
fn performance_lines(app: &App, th: &Theme, width: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(span("Performance", th.fg(th.faint)))];
    let bench = app
        .status
        .as_ref()
        .and_then(|s| s.session.as_ref())
        .and_then(|s| s.bench.as_ref());
    let Some(b) = bench else {
        out.push(Line::from(span(
            "No benchmark in this session.",
            th.fg(th.dim),
        )));
        return out;
    };
    let all = |sum: Option<&crate::model::BenchSummary>| sum.and_then(|s| s.all_core.clone());
    match (all(b.stock.as_ref()), all(b.tuned.as_ref())) {
        (Some(st), Some(tu)) => {
            let pct = if st.score > 0.0 {
                (tu.score / st.score - 1.0) * 100.0
            } else {
                0.0
            };
            let mhz = match (st.effective_mhz, tu.effective_mhz) {
                (Some(a), Some(b)) => format!(", {a:.0} -> {b:.0} MHz"),
                _ => String::new(),
            };
            out.extend(row(
                th,
                "All cores",
                &format!(
                    "score {:.0} -> {:.0} ({pct:+.1} %){mhz}",
                    st.score, tu.score
                ),
                th.fg(th.text),
                width,
            ));
        }
        (Some(_), None) => out.extend(row(
            th,
            "All cores",
            "stock measured; the tuned benchmark runs once validation passed",
            th.fg(th.dim),
            width,
        )),
        (None, _) => out.extend(row(th, "All cores", "not measured", th.fg(th.dim), width)),
    }
    if let Some(Ok(r)) = &app.results {
        let gains: Vec<f64> = r
            .cores
            .iter()
            .filter_map(|c| c.perf.as_ref()?.gain_mhz)
            .collect();
        if !gains.is_empty() {
            let mut sorted = gains.clone();
            sorted.sort_by(f64::total_cmp);
            let median = sorted[sorted.len() / 2];
            out.extend(row(
                th,
                "One core",
                &format!(
                    "each core alone gains {:+.0} MHz (median of {})",
                    median,
                    gains.len()
                ),
                th.fg(th.text),
                width,
            ));
        }
        for c in r
            .cores
            .iter()
            .filter(|c| c.perf.as_ref().is_some_and(|p| p.suspect))
        {
            let Some(p) = &c.perf else { continue };
            let mut text = format!(
                "Core {} gains {:.0} MHz at {} where about {:.0} were expected",
                c.core,
                p.gain_mhz.unwrap_or(0.0),
                p.offset.map_or_else(|| "?".into(), co_text),
                p.expected_mhz.unwrap_or(0.0)
            );
            let runs: Vec<String> = p
                .clock_check
                .iter()
                .map(|r| {
                    format!(
                        "{} {}",
                        co_text(r.offset),
                        r.effective_mhz
                            .map_or_else(|| "-".into(), |m| format!("{m:.0} MHz"))
                    )
                })
                .collect();
            if !runs.is_empty() {
                text.push_str(&format!("; clock check: {}", runs.join(", ")));
            }
            text.push_str(&match (p.checked, p.recommended) {
                (_, Some(r)) => format!(
                    ". It slows its own clock deeper down: recommended {}.",
                    co_text(r)
                ),
                (true, None) => ". The re-run measured normally: nothing changes.".into(),
                (false, None) => ". Not checked yet: 2 Session, C checks it.".into(),
            });
            out.extend(row(th, "", &text, th.fg(th.warn), width));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// 5 Log

fn draw_log(f: &mut Frame, app: &App, th: &Theme, area: Rect) {
    let w = usize::from(area.width);
    let indent = 16;
    let mut lines: Vec<Line<'static>> = Vec::new();
    for e in &app.events {
        let style = match e.level.as_str() {
            "error" => th.fg(th.bad),
            "warn" => th.fg(th.warn),
            _ => th.fg(th.text),
        };
        let head = format!("{}  {:<5} ", clock(e.at), e.level);
        let text = format!("{head}{}", clean(&e.message));
        for (i, l) in wrap(&text, w, indent).into_iter().enumerate() {
            if i == 0 {
                let (h, rest) = l.split_at(head.len().min(l.len()));
                lines.push(Line::from(vec![
                    span(h, th.fg(th.faint)),
                    span(rest, style),
                ]));
            } else {
                lines.push(Line::from(span(l, style)));
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(span("The log is empty.", th.fg(th.faint))));
    }
    let h = usize::from(area.height.saturating_sub(1));
    let end = lines
        .len()
        .saturating_sub(app.log_scroll.min(lines.len().saturating_sub(h)));
    let start = end.saturating_sub(h);
    let title = if app.log_scroll > 0 {
        format!(
            "Event log (times UTC), {} lines up from the newest",
            lines.len() - end
        )
    } else {
        "Event log (times UTC), newest at the bottom".into()
    };
    let mut shown = vec![Line::from(span(title, th.fg(th.faint)))];
    shown.extend(lines.drain(start..end));
    f.render_widget(Paragraph::new(shown), area);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    use crate::model::{Checks, Events, Pairing, Results, System, TelemetryRow};

    /// A busy 16-core machine: long reasons, a running test run, 16 paired devices with
    /// names the console font cannot draw, a restart in the telemetry (a hatched gap).
    fn busy_app() -> App {
        let cores: Vec<_> = (0..16)
            .map(|i| json!({ "core": i, "phase": "hardening_t2", "current": -45, "best": -44, "provisional": true, "in_test": i == 3, "crash_count": i % 3 }))
            .collect();
        let long = "The machine crashed three times during validation stage 4 \u{2014} the culprit could not be attributed to one core\u{2026}";
        let check = json!({
            "id": 12, "cores": (0..16).collect::<Vec<_>>(), "co": {}, "mode": "each", "minutes": 5,
            "workload": { "kind": "stress", "spec": { "backend": "mprime", "mode": "avx2", "fft": "heavy_short" }, "shape": "spectrum" },
            "state": "running", "reason": null, "started_at": 1_765_750_000_000_u64,
            "steps": (0..16).map(|i| json!({ "core": i, "state": if i < 3 { "passed" } else if i == 3 { "running" } else { "pending" } })).collect::<Vec<_>>()
        });
        let mut app = App::new("/run/zencurve/local.sock".into(), true);
        app.status = Some(
            serde_json::from_value(json!({
                "at": 1_765_750_100_000_u64,
                "daemon": { "state": "checking", "reason": long, "version": "0.1.0", "simulate": true },
                "session": { "id": 12, "status": "paused", "status_reason": format!("{long} (session)"), "phase": { "kind": "validating", "stage": 4, "of": 7, "index": 4 }, "poweroff_when_done": true,
                    "bench": { "stock": { "all_core": { "score": 18250.4, "effective_mhz": 5120.0 } }, "tuned": { "all_core": { "score": 18990.0, "effective_mhz": 5300.0 } } },
                    "contradicted_cores": [7], "validate_again_s": 12_000.0 },
                "test": { "label": "Check: core 3 alone at -22, the others idle", "duration_s": 300.0, "elapsed_s": 42.5 },
                "wait": { "reason": long, "until_at": 1_765_750_160_000_u64 },
                "cores": cores,
                "telemetry": { "tctl_c": 71.5, "package_w": 88.1, "vcore_v": 1.21, "core_mhz": { "0": 5450.0 } },
                "tools": [ { "name": "y-cruncher", "state": "downloading", "progress": 0.42 } ],
                "check": check.clone(),
                "machine": { "undecided": true }
            }))
            .unwrap(),
        );
        app.pairing = Some(
            serde_json::from_value::<Pairing>(json!({
                "url": "http://255.255.255.255:65535/#pair=ABCDEFGHIJKLMNOPQRST",
                "address": "http://255.255.255.255:65535/",
                "code": "ABCD-EFGH-IJKL-MNOP-QRST",
                "devices": (0..16).map(|i| json!({ "name": format!("Pixel 8 Pro \u{00DC} \u{1F600} phone {i:02}"), "last_seen_at": 0 })).collect::<Vec<_>>(),
                "max_devices": 16
            }))
            .unwrap(),
        );
        app.qr_override = Some(true);
        app.telemetry = (0..300_u32)
            .filter(|i| !(100..140).contains(i))
            .map(|i| TelemetryRow {
                at: 1_765_750_100_000 - u64::from(300 - i) * 2000,
                tctl_c: Some(40.0 + f64::from(i % 50)),
                package_w: None,
                vcore_v: Some(1.2),
                clock_mhz: Some(5000.0),
                boot_id: Some(if i < 100 { "a" } else { "b" }.into()),
            })
            .collect();
        app.results = Some(Ok(serde_json::from_value::<Results>(json!({
            "session_id": 12, "complete": false, "margin": 2,
            "cores": (0..16).map(|i| json!({ "core": i, "phase": "hardened", "validated": -30, "provisional": true, "recommended_bios": -28,
                "perf": { "offset": -30, "gain_mhz": 46.2, "expected_mhz": 195.6, "suspect": i == 7, "checked": true, "recommended": if i == 7 { json!(-15) } else { json!(null) },
                    "clock_check": [ { "offset": -30, "score": 1.0, "effective_mhz": 5548.0 }, { "offset": -15, "score": 1.1, "effective_mhz": null } ] },
                "contradicted": if i == 7 { json!({ "run_id": 11, "at": 1_766_043_900_000_u64, "offset": -30, "workload_label": "Prime95 AVX2 large", "unit": "5600K",
                    "message": "FATAL ERROR: Rounding was 0.4999999695, expected less than 0.4" }) } else { json!(null) } })).collect::<Vec<_>>(),
            "contradicted_cores": [7]
        })).unwrap()));
        app.events = serde_json::from_value::<Events>(json!({
            "events": (0..300_u64).map(|i| {
                let level = ["info", "warn", "error"][usize::try_from(i % 3).unwrap()];
                json!({ "id": i, "at": 1_765_750_000_000_u64 + i * 1000, "level": level, "message": long })
            }).collect::<Vec<_>>()
        })).unwrap().events;
        app.checks = Some(Ok(serde_json::from_value::<Checks>(json!({
            "current": (0..16).map(|i| (i.to_string(), json!(-i))).collect::<serde_json::Map<_, _>>(),
            "checks": [check.clone(), check]
        })).unwrap()));
        app.system = Some(serde_json::from_value::<System>(json!({
            "cpu": { "cores": (0..16).map(|i| json!({ "core": i, "rating": 196 - i, "rank": i + 1 })).collect::<Vec<_>>() }, "smu": { "co_range": [-50, 30] },
            "firmware_setup": true,
            "curve_shaper": { "supported": true, "check": { "verdict": "works", "at": 1765741300000_u64 } },
            "exchange": { "present": true, "written_at": 1765741300000_u64, "error": null }
        })).unwrap());
        app.form.set_cores(&app.cores());
        app
    }

    fn screen(app: &App, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app, &Theme::linux(), Instant::now()))
            .unwrap();
        let buf = t.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_owned()).collect())
            .collect()
    }

    /// On tty1 every glyph must be in the console font, the help line must stay on
    /// screen, and at 80x25 the pairing code must still be readable beside its QR.
    #[test]
    fn every_screen_fits_the_console_at_80x25_and_200x60_with_drawable_glyphs() {
        let mut app = busy_app();
        for (w, h) in [(80, 25), (200, 60)] {
            for tab in Tab::ALL {
                app.tab = tab;
                let rows = screen(&app, w, h);
                for (y, r) in rows.iter().enumerate() {
                    assert!(
                        r.chars().all(crate::glyph::drawable),
                        "{tab:?} {w}x{h} row {y} not drawable: {r}"
                    );
                }
                let help = rows.last().unwrap();
                assert!(
                    help.trim_start().starts_with(match tab {
                        Tab::Status => "1-5",
                        Tab::Results => "V recheck",
                        Tab::Session => "S start",
                        Tab::Test => "\u{2191}\u{2193} field",
                        Tab::Log => "\u{2191}\u{2193} PgUp",
                    }),
                    "{tab:?} {w}x{h}: help line {help}"
                );
                if tab == Tab::Status {
                    assert!(
                        rows.iter().any(|r| r.contains("ABCD-EFGH-IJKL-MNOP-QRST")),
                        "{w}x{h}: no pairing code\n{}",
                        rows.join("\n")
                    );
                }
                if tab == Tab::Status && w == 200 {
                    // The graphs, their restart included, in the font's glyphs too.
                    let all = rows.join("\n");
                    assert!(all.contains('\u{2591}') && all.contains("restart"), "{all}");
                }
            }
        }
    }

    /// The rank column appears with the ranks and goes away when `/api/system` has none.
    #[test]
    fn the_cores_table_shows_ranks_only_when_known() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        let rows = screen(&app, 200, 60).join("\n");
        assert!(rows.contains("Rank"), "{rows}");
        assert!(rows.contains("#16 "), "{rows}");
        // Equal ratings share a rank: marked as tied.
        app.system = Some(
            serde_json::from_value::<System>(json!({
                "cpu": { "cores": (0..16).map(|i| json!({ "core": i, "rating": 196, "rank": if i < 2 { 1 } else { i } })).collect::<Vec<_>>() }
            }))
            .unwrap(),
        );
        let rows = screen(&app, 200, 60).join("\n");
        assert!(rows.contains("#1= "), "{rows}");
        assert!(rows.contains("#2  "), "{rows}");
        app.system = Some(
            serde_json::from_value::<System>(json!({
                "cpu": { "cores": (0..16).map(|i| json!({ "core": i, "rating": null, "rank": null })).collect::<Vec<_>>() }
            }))
            .unwrap(),
        );
        let rows = screen(&app, 200, 60).join("\n");
        assert!(!rows.contains("Rank"), "{rows}");
    }

    /// Without a session (no cores table) the ranks show on one line, best first, equal
    /// ranks together; no line when no core has a rank.
    #[test]
    fn without_a_session_status_names_the_best_cores() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        let status = app.status.as_mut().unwrap();
        status.session = None;
        status.cores.clear();
        let ratings = [196, 196, 191, 166, 176, 171, 186, 181];
        // Dense ranking, as the daemon has it: equal ratings share a rank, no gap after.
        let ranks = [1, 1, 2, 7, 5, 6, 3, 4];
        app.system = Some(
            serde_json::from_value::<System>(json!({
                "cpu": { "cores": (0..8).map(|i| json!({ "core": i, "rating": ratings[i], "rank": ranks[i] })).collect::<Vec<_>>() }
            }))
            .unwrap(),
        );
        let rows = screen(&app, 200, 60).join("\n");
        assert!(
            rows.contains(
                "best first: 0, 1 (#1) \u{00B7} 2 (#2) \u{00B7} 6 (#3) \u{00B7} 7 (#4) \u{00B7} 4 (#5) \u{00B7} 5 (#6) \u{00B7} 3 (#7)"
            ),
            "{rows}"
        );
        app.system = Some(
            serde_json::from_value::<System>(json!({
                "cpu": { "cores": (0..8).map(|i| json!({ "core": i, "rating": null, "rank": null })).collect::<Vec<_>>() }
            }))
            .unwrap(),
        );
        assert!(!screen(&app, 200, 60).join("\n").contains("best first"));
    }

    /// "S starts one" only where the daemon accepts a start; the error state points at
    /// its reason instead.
    #[test]
    fn the_start_invitation_only_when_a_start_is_accepted() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        let set = |app: &mut App, state: &str| {
            let s = app.status.as_mut().unwrap();
            s.session = None;
            s.machine = None;
            s.daemon.state = state.into();
            s.daemon.reason = (state == "error").then(|| "The SMU does not answer.".into());
        };
        set(&mut app, "idle");
        assert!(screen(&app, 200, 60).join("\n").contains("S starts one"));
        set(&mut app, "error");
        let rows = screen(&app, 200, 60).join("\n");
        assert!(!rows.contains("S starts one"), "{rows}");
        assert!(rows.contains("The SMU does not answer."), "{rows}");
        assert!(rows.contains("once the reason above is fixed"), "{rows}");
    }

    /// A recheck that ended `error` with every other core passed alone (the owner read
    /// one as passed): its head names what was not tested, and that the cores never ran
    /// together.
    #[test]
    fn an_unfinished_recheck_never_reads_as_passed() {
        let check: Check = serde_json::from_value(json!({
            "id": 8, "preset": "recheck", "cores": [0, 1, 2], "mode": "each", "minutes": 5, "state": "error",
            "reason": "Core 0 could not be tested: zc-torture ended (code 10) without proof of a clean run.",
            "steps": [
                { "core": 0, "role": "alone", "state": "error", "ran_s": 300.0, "message": "zc-torture ended (code 10)" },
                { "core": 1, "role": "alone", "state": "passed", "ran_s": 300.0 },
                { "core": 2, "role": "alone", "state": "passed", "ran_s": 300.0 }
            ]
        }))
        .unwrap();
        let text: String = run_lines(&check, None, &Theme::linux(), 200)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(
            text.starts_with("Recheck #8 not finished: core 0 could not be tested"),
            "{text}"
        );
        assert!(text.contains("All cores together: not run"), "{text}");
    }

    /// A Curve Shaper check the firmware refused passes without its +10 step: it leads
    /// with the refusal, never with a plain "passed", and the step reads as not run.
    #[test]
    fn a_refused_curve_shaper_check_is_no_plain_pass() {
        let mut check: Check = serde_json::from_value(json!({
            "id": 9, "preset": "curve_shaper", "cores": [0], "mode": "each", "minutes": 0, "state": "passed",
            "reason": "This CPU's firmware refuses Curve Shaper changes at runtime.",
            "curve_shaper": { "verdict": "refused", "at": 1765741300000_u64 },
            "steps": [
                { "core": 0, "role": "baseline", "state": "passed", "vcore_v": 1.212 },
                { "core": 0, "role": "reference", "state": "passed", "vcore_v": 1.247 },
                { "core": 0, "role": "shaper", "state": "not_run" }
            ]
        }))
        .unwrap();
        let text = |check: &Check| -> String {
            run_lines(check, None, &Theme::linux(), 200)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                        + "\n"
                })
                .collect()
        };
        let refused = text(&check);
        assert!(
            refused.starts_with("Curve Shaper check #9: refused by the firmware"),
            "{refused}"
        );
        assert!(refused.contains("Curve Shaper +10: not run"), "{refused}");
        // The same steps without a verdict on the run (its +10 step skipped for another
        // reason): no refusal is made up from them.
        check.curve_shaper = None;
        check.reason = None;
        let plain = text(&check);
        assert!(!plain.contains("refused"), "{plain}");
    }

    /// A sheet value a later test run failed is never called final: the headline, the
    /// core's sentence, and validate again with its estimate.
    #[test]
    fn a_contradicted_value_is_not_final_and_validate_again_says_how_long() {
        let mut app = busy_app();
        app.tab = Tab::Results;
        if let Some(Ok(r)) = app.results.as_mut() {
            r.complete = true;
        }
        // The session that made the sheet has ended.
        app.status
            .as_mut()
            .unwrap()
            .session
            .as_mut()
            .unwrap()
            .status = "completed".into();
        let rows = screen(&app, 200, 60).join("\n");
        assert!(!rows.contains("Final: every value"), "{rows}");
        assert!(
            rows.contains("Not final: a later test failed core 7 at -30 (Prime95 AVX2 large, Dec 18 07:45 UTC, at FFT 5600K)."),
            "{rows}"
        );
        assert!(
            rows.contains("Validate again before entering it in the BIOS"),
            "{rows}"
        );
        assert!(rows.contains("about 3 h 20 min"), "{rows}");
        assert!(rows.contains("Core 7, test run #11: FATAL ERROR"), "{rows}");
        // Without the contradiction the same sheet is final.
        if let Some(Ok(r)) = app.results.as_mut() {
            r.contradicted_cores.clear();
            for c in &mut r.cores {
                c.contradicted = None;
            }
        }
        let rows = screen(&app, 200, 60).join("\n");
        assert!(
            rows.contains("Final: every value passed validation."),
            "{rows}"
        );
    }

    /// A validate-again session names the session it validates, and its stage 0 is the
    /// hardening again before validation.
    #[test]
    fn a_validate_again_session_says_whose_values_it_hardens_again() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        let sess = app.status.as_mut().unwrap().session.as_mut().unwrap();
        sess.status = "running".into();
        sess.validated_from = Some(1);
        sess.phase = Some(
            serde_json::from_value(
                json!({ "kind": "validating", "stage": 0, "of": 7, "index": 0 }),
            )
            .unwrap(),
        );
        let rows = screen(&app, 200, 60).join("\n");
        assert!(
            rows.contains("#12  hardening again (validates #1's values again)"),
            "{rows}"
        );
    }

    /// A step until one full pass shows the least and the most it still takes.
    #[test]
    fn a_full_pass_step_shows_its_least_and_most_time_left() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        app.qr_override = Some(false);
        app.status
            .as_mut()
            .unwrap()
            .test
            .as_mut()
            .unwrap()
            .full_pass_cap_s = Some(2700.0);
        for (w, h) in [(80, 25), (200, 60)] {
            let rows = screen(&app, w, h).join("\n");
            assert!(
                rows.contains("4:18 to 44:18 left, until one full pass"),
                "{rows}"
            );
        }
    }

    /// Positive offsets carry their `+`; the daemon's per-core note shows on Status and
    /// under the Results table.
    #[test]
    fn positive_offsets_show_their_plus_and_core_notes_show() {
        let mut app = busy_app();
        let status = app.status.as_mut().unwrap();
        status.cores[3].current = 5;
        status.cores[3].best = Some(5);
        status.cores[3].note = Some("Needs a positive offset to pass.".into());
        if let Some(Ok(r)) = app.results.as_mut() {
            r.cores[3].recommended_bios = Some(3);
            r.cores[3].note = Some("Holds +3: below it the core failed.".into());
        }
        app.tab = Tab::Status;
        let rows = screen(&app, 200, 60).join("\n");
        assert!(rows.contains("  +5    +5"), "{rows}");
        // The table's last column: as much of the note as fits.
        assert!(rows.contains("provisional, Needs a positive"), "{rows}");
        app.tab = Tab::Results;
        let rows = screen(&app, 200, 60).join("\n");
        assert!(rows.contains("   +3"), "{rows}");
        assert!(
            rows.contains("Core 3: Holds +3: below it the core failed."),
            "{rows}"
        );
    }

    /// The Curve Shaper verdict and the ZENCURVE drive, one line each on Status.
    #[test]
    fn status_names_the_curve_shaper_verdict_and_the_drive() {
        let mut app = busy_app();
        app.tab = Tab::Status;
        app.qr_override = Some(false);
        app.system = Some(
            serde_json::from_value::<System>(json!({
                "curve_shaper": { "supported": true, "reason": null, "check": { "verdict": "no_effect", "at": 1765741300000_u64 } },
                "exchange": { "present": true, "written_at": null, "error": "The ZENCURVE drive could not be mounted." }
            }))
            .unwrap(),
        );
        let rows = screen(&app, 200, 60).join("\n");
        assert!(
            rows.contains("Curve Shaper has no effect on this CPU"),
            "{rows}"
        );
        assert!(
            rows.contains("ZENCURVE drive: The ZENCURVE drive could not be mounted."),
            "{rows}"
        );
    }

    #[test]
    fn core_lists_are_ranges() {
        assert_eq!(cores_text(&[0, 1, 2, 3, 4, 5, 6, 7]), "0-7");
        assert_eq!(cores_text(&[0, 3, 6, 7]), "0,3,6,7");
        assert_eq!(cores_text(&[0, 1, 2, 3, 8]), "0-3,8");
        assert_eq!(cores_text(&[]), "");
    }

    const NOW: u64 = 1_765_750_100_000;

    /// (time, value) every `every_ms` from `from_ms` before NOW to `to_ms` before it.
    fn series(from_ms: u64, to_ms: u64, every_ms: u64, v: impl Fn(u64) -> f64) -> Vec<(u64, f64)> {
        (0..)
            .map(|i| NOW - from_ms + i * every_ms)
            .take_while(|at| *at <= NOW - to_ms)
            .map(|at| (at, v(NOW - at)))
            .collect()
    }

    #[test]
    fn the_graph_is_the_last_ten_minutes_newest_at_the_right() {
        // A sample a second for the last 5 minutes only, at 50 °C; 60 °C in the last minute.
        let samples = series(
            299_000,
            0,
            1000,
            |ago| if ago <= 60_000 { 60.0 } else { 50.0 },
        );
        let p = graph(&samples, NOW, 10, 2, 10.0).unwrap();
        assert!(p.cols[..5].iter().all(Option::is_none), "{p:?}");
        assert_eq!(p.cols[5..], [Some(1), Some(1), Some(1), Some(1), Some(4)]);
        assert_eq!((p.lo, p.hi), (50.0, 60.0), "{p:?}");
        // Older than the window, or from the future: not drawn.
        assert_eq!(
            graph(&[(NOW - 700_000, 1.0), (NOW + 1, 1.0)], NOW, 10, 2, 1.0),
            None
        );
    }

    #[test]
    fn a_gap_is_left_open_and_named_but_sparse_samples_are_one_line() {
        // History rows every 5 s (telemetry.db) up to 6 minutes ago, nothing for 83 s (the
        // machine restarted), then a sample a second; 200 columns of 3 s.
        let mut samples = series(598_000, 360_000, 5000, |_| 70.0);
        samples.extend(series(280_000, 0, 1000, |_| 70.0));
        let p = graph(&samples, NOW, 200, 2, 10.0).unwrap();
        let open: Vec<usize> = (0..200).filter(|i| p.cols[*i].is_none()).collect();
        assert_eq!(
            open,
            (80..106).collect::<Vec<_>>(),
            "only the restart is open"
        );
        let row = |at: u64, boot: &str| crate::model::TelemetryRow {
            at,
            boot_id: Some(boot.into()),
            ..Default::default()
        };
        let rows: Vec<_> = samples
            .iter()
            .map(|(at, _)| row(*at, if *at < NOW - 300_000 { "a" } else { "b" }))
            .collect();
        let text = |rows: &[crate::model::TelemetryRow]| -> String {
            time_axis(rows, NOW, 200)
                .into_iter()
                .map(|(t, _)| t)
                .collect()
        };
        let axis = text(&rows);
        assert!(axis.starts_with("10 min ago"), "{axis}");
        assert!(axis.ends_with("now"), "{axis}");
        assert_eq!(axis.find("restart"), Some(89), "under the gap: {axis}");
        // The same boot on both sides: the daemon did not run.
        let one: Vec<_> = samples.iter().map(|(at, _)| row(*at, "a")).collect();
        assert_eq!(text(&one).find("no data"), Some(89));
    }

    #[test]
    fn noise_does_not_fill_the_height() {
        // 0.004 V of jitter around 1.25 V on a scale at least 0.10 V tall: mid-height.
        let samples = series(599_000, 0, 1000, |ago| {
            if ago % 2000 == 0 { 1.248 } else { 1.252 }
        });
        let p = graph(&samples, NOW, 20, 4, 0.10).unwrap();
        let d = p.decimals;
        assert_eq!(
            (format!("{:.d$}", p.lo), format!("{:.d$}", p.hi)),
            ("1.20".into(), "1.30".into())
        );
        assert!(p.cols.iter().all(|c| matches!(c, Some(4 | 5))), "{p:?}");
        // A real swing uses the whole height (the newest 5 minutes at 1.1 V).
        let swing = series(
            599_000,
            0,
            1000,
            |ago| if ago < 300_000 { 1.1 } else { 1.4 },
        );
        let p = graph(&swing, NOW, 20, 4, 0.10).unwrap();
        assert_eq!((p.cols[0], p.cols[19]), (Some(8), Some(1)), "{p:?}");
    }

    #[test]
    fn the_scale_ends_on_round_numbers_around_the_data() {
        assert_eq!(scale(43.2, 82.6, 10.0), (40.0, 90.0, 0));
        assert_eq!(scale(4233.0, 5480.0, 300.0), (4000.0, 5500.0, 0));
        let (lo, hi, d) = scale(1.053, 1.355, 0.10);
        assert_eq!(
            (format!("{lo:.d$}"), format!("{hi:.d$}")),
            ("1.0".into(), "1.4".into())
        );
        // Not below zero for data that is not.
        assert_eq!(scale(2.0, 3.0, 20.0).0, 0.0);
        // A span below the values' precision: the data's range (and no endless loop).
        assert_eq!(scale(1e17, 1e17 + 16.0, 0.1), (1e17, 1e17 + 16.0, 0));
        let p = graph(&[(NOW, 1e17)], NOW, 10, 2, 0.1).unwrap();
        assert_eq!(p.cols[9], Some(1));
    }

    #[test]
    fn live_samples_continue_the_history() {
        let mut app = App::new("t".into(), false);
        let status = |at: u64, tctl: f64| -> Status {
            serde_json::from_value(json!({ "at": at, "telemetry": { "tctl_c": tctl, "core_mhz": { "0": 5000.0, "1": 5400.0 } },
                "test": { "stressed": [0] } }))
            .unwrap()
        };
        app.live_sample(&status(NOW - 1000, 50.0));
        app.live_sample(&status(NOW, 51.0));
        assert_eq!(
            app.telemetry.last().unwrap().clock_mhz,
            Some(5000.0),
            "the clock of the core under test"
        );
        // A history read up to NOW - 1000 keeps the newer live sample.
        app.history(vec![
            TelemetryRow {
                at: NOW - 2000,
                ..Default::default()
            },
            TelemetryRow {
                at: NOW - 1000,
                ..Default::default()
            },
        ]);
        assert_eq!(
            app.telemetry.iter().map(|r| r.at).collect::<Vec<_>>(),
            [NOW - 2000, NOW - 1000, NOW]
        );
        app.live_sample(&status(NOW + crate::app::WINDOW_MS, 52.0));
        assert_eq!(app.telemetry.len(), 1, "older than the window: gone");
    }
}
