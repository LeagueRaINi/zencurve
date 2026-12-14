//! The optional ESP32 supervisor: armed while a session is active, disarmed otherwise.
//! Used from one thread (the orchestrator, or the serve-only keeper without one).
//!
//! A device found at startup counts as possibly armed: it keeps its arming across the
//! cold cycle it performed, and our `HELLO` re-arms it with a fresh deadline. So `disarm`
//! sends `DISARM` until the device answers `OK`, whether or not this process armed it;
//! otherwise a parked or failed daemon would be cold-cycled forever.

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

#[derive(Debug)]
pub struct SupervisorCtl {
    shared: Arc<Shared>,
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
}

impl SupervisorCtl {
    pub fn absent(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            idle: None,
            path: None,
            armed: None,
            maybe_armed: false,
            last_arm_failure: None,
            last_disarm_failure: None,
        }
    }

    /// Finds the device if one is attached. A found device counts as possibly armed.
    pub fn connect(shared: Arc<Shared>) -> Self {
        let mut me = Self::absent(shared);
        match Supervisor::connect() {
            Ok(Some(sup)) => {
                tracing::info!(path = %sup.path().display(), "supervisor connected");
                me.path = Some(sup.path().to_owned());
                me.idle = Some(sup);
                me.maybe_armed = true;
                lock(&me.shared.supervisor).present = true;
                me.publish();
            }
            Ok(None) => tracing::info!("no supervisor attached"),
            Err(e) => tracing::warn!("supervisor discovery: {e}"),
        }
        me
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
            let path = self.path.as_ref()?;
            match Supervisor::open(path) {
                Ok(s) => self.idle = Some(s),
                Err(e) => {
                    tracing::warn!("reopening the supervisor at {}: {e}", path.display());
                    return None;
                }
            }
        }
        self.idle.as_mut()
    }

    pub fn arm(&mut self) {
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
                tracing::warn!("arming the supervisor: {e}");
                self.last_arm_failure = Some(Instant::now());
            }
        }
        self.publish();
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
                        tracing::warn!("disarming the supervisor: {e}");
                        self.last_disarm_failure = Some(Instant::now());
                    }
                },
                Err(e) => tracing::warn!("stopping the supervisor heartbeat: {e}"),
            }
            self.publish();
            return;
        }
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
                tracing::warn!("disarming the supervisor: {e}");
                // A dead link is reopened by the next attempt.
                self.idle = None;
                self.last_disarm_failure = Some(Instant::now());
            }
        }
        self.publish();
    }
}
