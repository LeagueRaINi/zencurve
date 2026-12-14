//! The supervisor's state machine. Pure: the caller supplies a monotonic millisecond clock
//! and the debounced power-LED level, and applies [`Device::outputs`] to the power-switch
//! optocoupler after every call.
//!
//! ```text
//!             ARM                  HB/HELLO/ARM refresh the deadline
//! Disarmed ─────────► Armed ◄────────────────────────────────┐
//!    ▲                  │ no HB for timeout_s                │ HELLO/HB/ARM
//!    │ DISARM (any)     ▼                                    │
//!    │              Cycling ──(cycle done, armed)──► BootGrace
//!    │   CYCLE ───►  hold PWR 6 s, wait 5 s,           │ no HELLO for boot_grace_s:
//!    │               press 0.5 s, confirm LED  ◄───────┘ cycle again, at most 3 in a row
//!    │                                                   │ 3rd grace expired
//!    │                                                   ▼
//!    └──────────── GaveUp ◄── hold PWR 6 s (forced off, stays off)
//!                   HELLO/HB/ARM (someone powered the PC on) -> Armed
//! ```
//!
//! A running cycle is never interrupted: commands during it only change what follows
//! (after DISARM the device ends up Disarmed instead of in BootGrace).

use crate::wire::{Cause, ErrorCode, LastAction, Outcome, Power, Request, Response, Stamp};

/// Cold-cycle timing, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Power switch held to force the PC off (ATX override is 4 s).
    pub hold_off_ms: u64,
    /// Pause with the PC off before pressing again.
    pub off_wait_ms: u64,
    /// Power-on press length.
    pub press_ms: u64,
    /// How long the power LED may take to come on after the press.
    pub power_on_confirm_ms: u64,
}

impl Timing {
    /// DESIGN.md §7: hold 6 s, wait 5 s, press 0.5 s, confirm via power LED.
    pub const DEFAULT: Timing = Timing {
        hold_off_ms: 6_000,
        off_wait_ms: 5_000,
        press_ms: 500,
        power_on_confirm_ms: 10_000,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceConfig {
    /// Reported in the `HELLO` reply.
    pub fw_version: &'static str,
    pub timing: Timing,
    /// Cycles without a sign of life in between before giving up (DESIGN.md: 3).
    pub max_cycles_in_row: u8,
}

impl DeviceConfig {
    pub const fn new(fw_version: &'static str) -> Self {
        Self {
            fw_version,
            timing: Timing::DEFAULT,
            max_cycles_in_row: 3,
        }
    }
}

/// Read model of the supervision state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    Disarmed,
    Armed,
    BootGrace,
    Cycling,
    GaveUp,
}

/// What the pins should be now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Outputs {
    /// Power-switch optocoupler conducting ("button pressed").
    pub power_switch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arm {
    timeout_ms: u64,
    grace_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Off, wait, on.
    Full,
    /// Forced off only (give-up).
    OffOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    HoldOff,
    OffWait,
    Press,
    ConfirmOn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cycle {
    kind: Kind,
    step: Step,
    until: u64,
    /// LED read off at the end of the hold and stayed off through the wait.
    off_seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Disarmed,
    Armed { deadline: u64 },
    Grace { deadline: u64 },
    Cycling(Cycle),
    GaveUp,
}

#[derive(Debug)]
pub struct Device {
    cfg: DeviceConfig,
    mode: Mode,
    arm: Option<Arm>,
    cycles_in_row: u8,
    /// Unix milliseconds minus device milliseconds, learned from `HELLO <v> <unix>`.
    wall_offset_ms: Option<i64>,
    last: Option<LastAction>,
    last_dirty: bool,
}

impl Device {
    /// A freshly reset device: disarmed (the host re-arms after a device reset), with the
    /// last action recovered from persistent memory.
    pub fn new(cfg: DeviceConfig, last: Option<LastAction>) -> Self {
        Self {
            cfg,
            mode: Mode::Disarmed,
            arm: None,
            cycles_in_row: 0,
            wall_offset_ms: None,
            last,
            last_dirty: false,
        }
    }

    pub fn state(&self) -> State {
        match self.mode {
            Mode::Disarmed => State::Disarmed,
            Mode::Armed { .. } => State::Armed,
            Mode::Grace { .. } => State::BootGrace,
            Mode::Cycling(_) => State::Cycling,
            Mode::GaveUp => State::GaveUp,
        }
    }

    pub fn last(&self) -> Option<LastAction> {
        self.last
    }

    /// Consecutive cycles without a sign of life from the host.
    pub fn cycles_in_row(&self) -> u8 {
        self.cycles_in_row
    }

    pub fn outputs(&self) -> Outputs {
        let power_switch = match self.mode {
            Mode::Cycling(c) => match c.step {
                Step::HoldOff | Step::Press => true,
                Step::OffWait | Step::ConfirmOn => false,
            },
            Mode::Disarmed | Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp => false,
        };
        Outputs { power_switch }
    }

    /// The last action if it changed since the previous call: persist it.
    pub fn take_changed_last(&mut self) -> Option<LastAction> {
        if core::mem::take(&mut self.last_dirty) {
            self.last
        } else {
            None
        }
    }

    /// Executes a request; the reply goes back to the host.
    pub fn handle(&mut self, req: &Request<'_>, now_ms: u64, led_on: bool) -> Response<'static> {
        match *req {
            Request::Hello {
                host_version: _,
                unix_time,
            } => {
                if let Some(unix) = unix_time {
                    let unix_ms = i64::try_from(unix.saturating_mul(1000)).unwrap_or(i64::MAX);
                    let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
                    self.wall_offset_ms = Some(unix_ms.saturating_sub(now));
                }
                self.host_alive(now_ms);
                Response::Hello {
                    fw_version: self.cfg.fw_version,
                    power: Power::from_led(led_on),
                }
            }
            Request::Arm {
                timeout_s,
                boot_grace_s,
            } => {
                let arm = Arm {
                    timeout_ms: u64::from(timeout_s) * 1000,
                    grace_ms: u64::from(boot_grace_s) * 1000,
                };
                self.arm = Some(arm);
                self.cycles_in_row = 0;
                match self.mode {
                    // The new arming applies to the boot grace that follows the cycle.
                    Mode::Cycling(_) => {}
                    Mode::Disarmed | Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp => {
                        self.mode = Mode::Armed {
                            deadline: now_ms.saturating_add(arm.timeout_ms),
                        };
                    }
                }
                Response::Ok
            }
            Request::Heartbeat { seq } => {
                if self.arm.is_none() {
                    return Response::Err(ErrorCode::NotArmed);
                }
                self.host_alive(now_ms);
                Response::Beat { seq }
            }
            Request::Disarm => {
                self.arm = None;
                self.cycles_in_row = 0;
                match self.mode {
                    Mode::Cycling(_) => {}
                    Mode::Disarmed | Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp => {
                        self.mode = Mode::Disarmed;
                    }
                }
                Response::Ok
            }
            Request::Cycle => match self.mode {
                Mode::Cycling(_) => Response::Err(ErrorCode::Busy),
                Mode::Disarmed | Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp => {
                    self.cycles_in_row = 0;
                    self.start_cycle(Kind::Full, Cause::HostRequest, now_ms);
                    Response::Ok
                }
            },
            Request::Last => Response::Last(self.last),
        }
    }

    /// Advances timers. Call often (every few milliseconds) with the debounced LED level.
    pub fn tick(&mut self, now_ms: u64, led_on: bool) {
        match self.mode {
            Mode::Armed { deadline } if now_ms >= deadline => {
                self.start_cycle(Kind::Full, Cause::HeartbeatTimeout, now_ms);
            }
            Mode::Grace { deadline } if now_ms >= deadline => {
                if self.cycles_in_row >= self.cfg.max_cycles_in_row {
                    self.start_cycle(Kind::OffOnly, Cause::GaveUp, now_ms);
                } else {
                    self.start_cycle(Kind::Full, Cause::BootTimeout, now_ms);
                }
            }
            Mode::Cycling(c) => self.step_cycle(c, now_ms, led_on),
            Mode::Disarmed | Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp => {}
        }
    }

    fn host_alive(&mut self, now_ms: u64) {
        self.cycles_in_row = 0;
        match (self.mode, self.arm) {
            (Mode::Armed { .. } | Mode::Grace { .. } | Mode::GaveUp, Some(arm)) => {
                self.mode = Mode::Armed {
                    deadline: now_ms.saturating_add(arm.timeout_ms),
                };
            }
            (Mode::Grace { .. } | Mode::GaveUp, None) => self.mode = Mode::Disarmed,
            // A cycle runs to completion; a live host then ends the boot grace at once.
            (Mode::Cycling(_), _) | (Mode::Disarmed, _) | (Mode::Armed { .. }, None) => {}
        }
    }

    fn stamp(&self, now_ms: u64) -> Stamp {
        match self.wall_offset_ms {
            Some(offset) => {
                let now = i64::try_from(now_ms).unwrap_or(i64::MAX);
                Stamp::Unix(u64::try_from(now.saturating_add(offset)).unwrap_or(0) / 1000)
            }
            None => Stamp::Uptime(now_ms / 1000),
        }
    }

    fn start_cycle(&mut self, kind: Kind, cause: Cause, now_ms: u64) {
        // Written before the first pin change: if the ESP dies mid-cycle (powered from the
        // PC), LAST still shows the attempt as in-progress.
        self.set_last(LastAction {
            at: self.stamp(now_ms),
            cause,
            outcome: Outcome::InProgress,
        });
        if kind == Kind::Full {
            self.cycles_in_row = self.cycles_in_row.saturating_add(1);
        }
        self.mode = Mode::Cycling(Cycle {
            kind,
            step: Step::HoldOff,
            until: now_ms.saturating_add(self.cfg.timing.hold_off_ms),
            off_seen: false,
        });
    }

    fn step_cycle(&mut self, mut c: Cycle, now_ms: u64, led_on: bool) {
        let t = self.cfg.timing;
        match c.step {
            Step::HoldOff if now_ms >= c.until => match c.kind {
                Kind::OffOnly => {
                    let outcome = if led_on {
                        Outcome::PowerOffFailed
                    } else {
                        Outcome::PoweredOff
                    };
                    return self.finish_cycle(c, outcome, now_ms);
                }
                Kind::Full => {
                    c.off_seen = !led_on;
                    c.step = Step::OffWait;
                    c.until = now_ms.saturating_add(t.off_wait_ms);
                }
            },
            Step::OffWait => {
                c.off_seen &= !led_on;
                if now_ms >= c.until {
                    c.step = Step::Press;
                    c.until = now_ms.saturating_add(t.press_ms);
                }
            }
            Step::Press if now_ms >= c.until => {
                c.step = Step::ConfirmOn;
                c.until = now_ms.saturating_add(t.power_on_confirm_ms);
            }
            Step::ConfirmOn if led_on || now_ms >= c.until => {
                let outcome = if !c.off_seen {
                    Outcome::PowerOffFailed
                } else if led_on {
                    Outcome::PowerOnConfirmed
                } else {
                    Outcome::PowerOnUnconfirmed
                };
                return self.finish_cycle(c, outcome, now_ms);
            }
            Step::HoldOff | Step::Press | Step::ConfirmOn => {}
        }
        self.mode = Mode::Cycling(c);
    }

    fn finish_cycle(&mut self, c: Cycle, outcome: Outcome, now_ms: u64) {
        if let Some(mut last) = self.last {
            last.outcome = outcome;
            self.set_last(last);
        }
        self.mode = match (c.kind, self.arm) {
            (Kind::OffOnly, _) => Mode::GaveUp,
            (Kind::Full, Some(arm)) => Mode::Grace {
                deadline: now_ms.saturating_add(arm.grace_ms),
            },
            (Kind::Full, None) => Mode::Disarmed,
        };
    }

    fn set_last(&mut self, last: LastAction) {
        self.last = Some(last);
        self.last_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const T: Timing = Timing::DEFAULT;
    const FULL_CYCLE_MS: u64 = T.hold_off_ms + T.off_wait_ms + T.press_ms + 100;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PcKind {
        Normal,
        /// Wedged firmware/EC: the power button does nothing.
        IgnoresButton,
        /// Goes off on the hold, then never powers on again (e.g. PSU latched off).
        StaysDeadOnceOff,
    }

    /// A PC behind the front-panel header: a press powers it on, a 4 s hold forces it
    /// off. The power LED follows the power state.
    #[derive(Debug)]
    struct Pc {
        on: bool,
        kind: PcKind,
        pressed_since: Option<u64>,
        forced_off: bool,
        dead: bool,
    }

    impl Pc {
        fn apply(&mut self, now: u64, pressed: bool) {
            if self.kind == PcKind::IgnoresButton {
                return;
            }
            match (self.pressed_since, pressed) {
                (None, true) => {
                    self.pressed_since = Some(now);
                    self.forced_off = false;
                    self.on |= !self.dead;
                }
                (Some(since), true) if now - since >= 4_000 && !self.forced_off => {
                    self.on = false;
                    self.forced_off = true;
                    self.dead = self.kind == PcKind::StaysDeadOnceOff;
                }
                (Some(_), false) => self.pressed_since = None,
                (Some(_), true) | (None, false) => {}
            }
        }
    }

    struct Rig {
        dev: Device,
        pc: Pc,
        now: u64,
        /// Every LAST the firmware would have persisted, in order.
        persisted: Vec<LastAction>,
        /// Power-switch closures (hold or press).
        presses: u32,
        /// Power switch state last applied to the PC.
        pressed: bool,
    }

    impl Rig {
        fn new(pc_on: bool, kind: PcKind) -> Self {
            Rig {
                dev: Device::new(DeviceConfig::new("test"), None),
                pc: Pc {
                    on: pc_on,
                    kind,
                    pressed_since: None,
                    forced_off: false,
                    dead: false,
                },
                now: 0,
                persisted: Vec::new(),
                presses: 0,
                pressed: false,
            }
        }

        fn send(&mut self, line: &str) -> Response<'static> {
            match Request::parse(line) {
                Ok(req) => self.dev.handle(&req, self.now, self.pc.on),
                Err(code) => Response::Err(code),
            }
        }

        /// Advances `ms` in 10 ms steps, like the firmware loop.
        fn run(&mut self, ms: u64) {
            let end = self.now + ms;
            while self.now < end {
                self.now += 10;
                self.dev.tick(self.now, self.pc.on);
                let pressed = self.dev.outputs().power_switch;
                self.presses += u32::from(pressed && !self.pressed);
                self.pressed = pressed;
                self.pc.apply(self.now, pressed);
                if let Some(last) = self.dev.take_changed_last() {
                    self.persisted.push(last);
                }
            }
        }

        fn last(&self) -> Option<(Cause, Outcome)> {
            self.dev.last().map(|l| (l.cause, l.outcome))
        }
    }

    #[test]
    fn heartbeats_keep_the_pc_alone() {
        let mut r = Rig::new(true, PcKind::Normal);
        assert_eq!(
            r.send("HELLO host 1000"),
            Response::Hello {
                fw_version: "test",
                power: Power::On
            }
        );
        assert_eq!(r.send("ARM 10 60"), Response::Ok);
        for seq in 0..30 {
            r.run(9_000);
            assert_eq!(r.send(&std::format!("HB {seq}")), Response::Beat { seq });
        }
        assert_eq!(r.dev.state(), State::Armed);
        assert_eq!(r.presses, 0);
        assert_eq!(r.send("LAST"), Response::Last(None));
    }

    #[test]
    fn lost_heartbeat_cold_cycles_and_reports_it() {
        let mut r = Rig::new(true, PcKind::Normal);
        r.send("HELLO host 1765700000");
        r.send("ARM 10 60");
        r.run(9_990);
        assert_eq!(r.dev.state(), State::Armed, "not before the timeout");
        r.run(10);
        assert_eq!(r.dev.state(), State::Cycling);
        r.run(T.hold_off_ms);
        assert!(!r.pc.on, "forced off by the 6 s hold");
        r.run(T.off_wait_ms + T.press_ms + 100);
        assert!(r.pc.on, "pressed back on");
        assert_eq!(r.presses, 2);
        assert_eq!(r.dev.state(), State::BootGrace);
        let expected = LastAction {
            at: Stamp::Unix(1_765_700_010),
            cause: Cause::HeartbeatTimeout,
            outcome: Outcome::PowerOnConfirmed,
        };
        assert_eq!(r.send("LAST"), Response::Last(Some(expected)));
        // Persisted before the first pin change, then again with the outcome.
        assert_eq!(r.persisted.len(), 2);
        assert_eq!(r.persisted[0].outcome, Outcome::InProgress);
        assert_eq!(r.persisted[1], expected);
        // The host boots and says hello within the grace: supervision resumes.
        r.run(30_000);
        r.send("HELLO host 1765700100");
        assert_eq!((r.dev.state(), r.dev.cycles_in_row()), (State::Armed, 0));
    }

    #[test]
    fn three_unanswered_cycles_then_the_pc_stays_off() {
        let mut r = Rig::new(true, PcKind::Normal);
        r.send("ARM 10 60");
        r.run(10_000 + FULL_CYCLE_MS);
        assert_eq!(
            (r.dev.state(), r.dev.cycles_in_row()),
            (State::BootGrace, 1)
        );
        r.run(60_000 + FULL_CYCLE_MS);
        assert_eq!(
            (r.dev.state(), r.dev.cycles_in_row()),
            (State::BootGrace, 2)
        );
        assert_eq!(r.last().map(|l| l.0), Some(Cause::BootTimeout));
        r.run(60_000 + FULL_CYCLE_MS);
        assert_eq!(
            (r.dev.state(), r.dev.cycles_in_row()),
            (State::BootGrace, 3)
        );
        assert!(r.pc.on);
        r.run(60_000 + T.hold_off_ms + 100);
        assert_eq!(r.dev.state(), State::GaveUp);
        assert!(!r.pc.on);
        assert_eq!(r.last(), Some((Cause::GaveUp, Outcome::PoweredOff)));
        // Never handed the wall clock: stamped in device uptime.
        assert!(matches!(r.dev.last().map(|l| l.at), Some(Stamp::Uptime(_))));
        let presses = r.presses;
        r.run(3_600_000);
        assert_eq!(r.presses, presses, "stays off");
        // The owner powers the PC on by hand; the daemon says hello: supervision resumes.
        r.pc.on = true;
        r.send("HELLO host");
        assert_eq!(r.dev.state(), State::Armed);
    }

    #[test]
    fn disarm_stops_supervision_but_never_aborts_a_running_cycle() {
        let mut r = Rig::new(true, PcKind::Normal);
        r.send("ARM 10 60");
        r.send("DISARM");
        r.run(3_600_000);
        assert_eq!((r.dev.state(), r.presses), (State::Disarmed, 0));

        r.send("ARM 10 60");
        r.run(10_000 + 1_000);
        assert_eq!(r.dev.state(), State::Cycling);
        assert_eq!(r.send("DISARM"), Response::Ok);
        assert_eq!(
            r.dev.state(),
            State::Cycling,
            "aborting mid-hold could leave the PC off"
        );
        r.run(FULL_CYCLE_MS);
        assert_eq!(r.dev.state(), State::Disarmed);
        assert!(r.pc.on);
    }

    #[test]
    fn host_cycle_request_runs_once_and_rejects_overlap() {
        let mut r = Rig::new(true, PcKind::Normal);
        assert_eq!(r.send("CYCLE"), Response::Ok);
        r.run(100);
        assert_eq!(r.send("CYCLE"), Response::Err(ErrorCode::Busy));
        r.run(FULL_CYCLE_MS);
        assert_eq!(r.dev.state(), State::Disarmed, "not armed: no boot grace");
        assert!(r.pc.on);
        assert_eq!(r.presses, 2, "hold + press");
        assert_eq!(
            r.last(),
            Some((Cause::HostRequest, Outcome::PowerOnConfirmed))
        );
    }

    #[test]
    fn cycle_outcome_follows_the_power_led() {
        let cases = [
            (true, PcKind::Normal, Outcome::PowerOnConfirmed),
            // The hold turns an off PC on and forces it off again; the press turns it on.
            (false, PcKind::Normal, Outcome::PowerOnConfirmed),
            (true, PcKind::IgnoresButton, Outcome::PowerOffFailed),
            (true, PcKind::StaysDeadOnceOff, Outcome::PowerOnUnconfirmed),
        ];
        for (pc_on, kind, outcome) in cases {
            let mut r = Rig::new(pc_on, kind);
            r.send("CYCLE");
            r.run(FULL_CYCLE_MS + T.power_on_confirm_ms);
            assert_eq!(r.dev.state(), State::Disarmed, "{kind:?}");
            assert_eq!(
                r.last(),
                Some((Cause::HostRequest, outcome)),
                "{kind:?} on={pc_on}"
            );
            assert_eq!(
                r.pc.on,
                outcome != Outcome::PowerOnUnconfirmed,
                "{kind:?} on={pc_on}"
            );
        }
    }
}
