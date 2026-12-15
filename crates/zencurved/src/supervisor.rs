//! The optional ESP32 supervisor: armed while a session is active, disarmed otherwise.
//! Used from one thread (the orchestrator, or the serve-only keeper without one).
//!
//! A device found (at startup or later) counts as possibly armed: it keeps its arming
//! across the cold cycle it performed, and our `HELLO` re-arms it with a fresh deadline.
//! So `disarm` sends `DISARM` until the device answers `OK`, whether or not this process
//! armed it; otherwise a parked or failed daemon would be cold-cycled forever. A device
//! that enumerates late (USB CDC after a cold cycle) or comes back after an unplug is found
//! by `poll`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use zc_core::ColdCycle;
use zc_supervisor::{Discovery, Heartbeat, HeartbeatConfig, HeartbeatHandle, Supervisor};

use crate::shared::{Shared, lock};

/// Re-arming after a failure is retried at most this often.
const ARM_RETRY: Duration = Duration::from_secs(60);
/// A failed `DISARM` is retried at most this often (well inside the device's timeout).
const DISARM_RETRY: Duration = Duration::from_secs(10);
/// Looking for a device that is not (or no longer) there.
const DISCOVERY_RETRY: Duration = Duration::from_secs(5);
/// The same kind of warning at most this often.
const WARN_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct SupervisorCtl {
    shared: Arc<Shared>,
    /// Look for a device at all (not when simulated).
    discover: bool,
    last_discovery: Option<Instant>,
    /// Open connection without our heartbeat.
    idle: Option<Supervisor>,
    /// Where the device was found (reopened after a disarm or a lost link).
    path: Option<PathBuf>,
    /// Our heartbeat runs.
    armed: Option<HeartbeatHandle>,
    /// The device may be armed without our heartbeat: until a `DISARM` is answered `OK`.
    maybe_armed: bool,
    last_arm_failure: Option<Instant>,
    last_disarm_failure: Option<Instant>,
    last_disarm_error: Option<String>,
    last_warning: Option<Instant>,
}

impl SupervisorCtl {
    pub fn absent(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            discover: false,
            last_discovery: None,
            idle: None,
            path: None,
            armed: None,
            maybe_armed: false,
            last_arm_failure: None,
            last_disarm_failure: None,
            last_disarm_error: None,
            last_warning: None,
        }
    }

    /// Looks for the device now, and from then on in `poll`.
    pub fn connect(shared: Arc<Shared>) -> Self {
        let mut me = Self::absent(shared);
        me.discover = true;
        me.discover_now();
        me
    }

    /// Repeated warnings (an unplugged device, a dead link) at most once a minute.
    fn warn(&mut self, message: &str) {
        if self.last_warning.is_some_and(|t| t.elapsed() < WARN_EVERY) {
            tracing::debug!("{message}");
            return;
        }
        self.last_warning = Some(Instant::now());
        tracing::warn!("{message}");
    }

    fn discover_now(&mut self) {
        self.last_discovery = Some(Instant::now());
        // Only Espressif ports are probed (zc_supervisor::Discovery).
        match Supervisor::connect() {
            Ok(Some(sup)) => {
                tracing::info!(path = %sup.path().display(), "supervisor connected");
                self.path = Some(sup.path().to_owned());
                self.idle = Some(sup);
                self.maybe_armed = true;
                self.last_disarm_failure = None;
                {
                    let mut v = lock(&self.shared.supervisor);
                    v.present = true;
                    v.lost = false;
                }
                self.publish();
            }
            Ok(None) => tracing::debug!("no supervisor attached"),
            Err(e) => self.warn(&format!("supervisor discovery: {e}")),
        }
    }

    /// Finds a device that appeared, notices one that disappeared (only while our
    /// heartbeat does not run: the heartbeat reconnects by itself).
    pub fn poll(&mut self) {
        if !self.discover || self.armed.is_some() {
            return;
        }
        match &self.path {
            Some(path) if !path.exists() => {
                // Once per disappearance, not subject to the shared rate limit.
                tracing::warn!("the supervisor at {} is gone", path.display());
                self.path = None;
                self.idle = None;
                // Nothing reaches it now; once it is back it counts as armed again.
                self.maybe_armed = false;
                {
                    let mut v = lock(&self.shared.supervisor);
                    v.present = false;
                    v.lost = true;
                }
                self.publish();
            }
            Some(_) => {}
            None => {
                if self
                    .last_discovery
                    .is_none_or(|t| t.elapsed() >= DISCOVERY_RETRY)
                {
                    self.discover_now();
                }
            }
        }
    }

    fn publish(&self) {
        lock(&self.shared.supervisor).armed = self.armed.is_some() || self.maybe_armed;
        self.shared.bump();
    }

    /// A `DISARM` is still owed (the device may cold-cycle us).
    pub fn disarm_pending(&self) -> bool {
        self.armed.is_none() && self.maybe_armed
    }

    /// The device's last power action (crash evidence).
    pub fn last(&mut self) -> Option<ColdCycle> {
        let sup = self.idle.as_mut()?;
        match sup.last() {
            Ok(last) => {
                let cc = last.as_ref().map(zc_supervisor::cold_cycle);
                lock(&self.shared.supervisor).last = cc.clone();
                self.shared.bump();
                cc
            }
            Err(e) => {
                tracing::warn!("supervisor LAST: {e}");
                None
            }
        }
    }

    /// The open connection, reopening `path` if needed.
    fn connection(&mut self) -> Option<&mut Supervisor> {
        if self.idle.is_none() {
            let path = self.path.clone()?;
            match Supervisor::open(&path) {
                Ok(s) => self.idle = Some(s),
                Err(e) => {
                    self.warn(&format!(
                        "reopening the supervisor at {}: {e}",
                        path.display()
                    ));
                    return None;
                }
            }
        }
        self.idle.as_mut()
    }

    pub fn arm(&mut self) {
        self.poll();
        if self.armed.is_some() || self.path.is_none() {
            return;
        }
        if self
            .last_arm_failure
            .is_some_and(|t| t.elapsed() < ARM_RETRY)
        {
            return;
        }
        if self.connection().is_none() {
            self.last_arm_failure = Some(Instant::now());
            return;
        }
        let Some(sup) = self.idle.take() else {
            return;
        };
        let armed = Heartbeat::arm(sup, Discovery::system(), HeartbeatConfig::default())
            .and_then(Heartbeat::spawn);
        match armed {
            Ok(handle) => {
                self.armed = Some(handle);
                self.last_arm_failure = None;
            }
            Err(e) => {
                // N4: an earlier arming may still run on the device with nobody feeding
                // it: tell it to stand down rather than let it cold-cycle this machine.
                self.warn(&format!("arming the supervisor: {e}; disarming it"));
                self.last_arm_failure = Some(Instant::now());
                self.maybe_armed = true;
                self.last_disarm_failure = None;
                self.disarm();
            }
        }
        self.publish();
    }

    /// Power actions: a present device must answer `DISARM` with `OK` now (no retry
    /// interval). Absent: nothing to confirm.
    pub fn confirm_disarm(&mut self) -> Result<(), String> {
        self.poll();
        // N10: a device that just re-enumerated may still be armed: look once more.
        if self.discover && self.path.is_none() && self.armed.is_none() {
            self.discover_now();
        }
        if self.path.is_none() && self.armed.is_none() {
            return Ok(());
        }
        // Even a device we believe disarmed is told again: it must confirm now.
        self.maybe_armed = true;
        for _ in 0..2 {
            self.last_disarm_failure = None;
            self.disarm();
            if !self.disarm_pending() && self.armed.is_none() {
                return Ok(());
            }
        }
        Err(self
            .last_disarm_error
            .clone()
            .unwrap_or_else(|| "no answer".into()))
    }

    /// Stops our heartbeat and sends `DISARM`; only an `OK` clears the owed disarm. A failed
    /// attempt is retried by the next call (at most every `DISARM_RETRY`).
    pub fn disarm(&mut self) {
        if let Some(handle) = self.armed.take() {
            self.maybe_armed = true;
            match handle.stop() {
                Ok(mut hb) => match hb.disarm() {
                    Ok(()) => self.maybe_armed = false,
                    Err(e) => {
                        self.warn(&format!("disarming the supervisor: {e}"));
                        self.last_disarm_error = Some(e.to_string());
                        self.last_disarm_failure = Some(Instant::now());
                    }
                },
                Err(e) => {
                    self.warn(&format!("stopping the supervisor heartbeat: {e}"));
                    self.last_disarm_error = Some(e.to_string());
                }
            }
            self.publish();
            return;
        }
        self.poll();
        if !self.maybe_armed
            || self
                .last_disarm_failure
                .is_some_and(|t| t.elapsed() < DISARM_RETRY)
        {
            return;
        }
        let result = match self.connection() {
            Some(sup) => sup.disarm().map_err(|e| e.to_string()),
            None => Err("device not reachable".into()),
        };
        match result {
            Ok(()) => {
                self.maybe_armed = false;
                self.last_disarm_failure = None;
            }
            Err(e) => {
                self.warn(&format!("disarming the supervisor: {e}"));
                self.last_disarm_error = Some(e);
                // A dead link is reopened by the next attempt.
                self.idle = None;
                self.last_disarm_failure = Some(Instant::now());
            }
        }
        self.publish();
    }
}
