//! The optional ESP32 supervisor: armed while a session is active, disarmed otherwise.
//! Used only from the orchestrator thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use zc_core::ColdCycle;
use zc_supervisor::{Discovery, Heartbeat, HeartbeatConfig, HeartbeatHandle, Supervisor};

use crate::shared::{Shared, lock};

/// Re-arming after a failure is retried at most this often.
const ARM_RETRY: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct SupervisorCtl {
    shared: Arc<Shared>,
    /// Connected and not armed.
    idle: Option<Supervisor>,
    /// Where the device was found (reopened to re-arm after a disarm).
    path: Option<PathBuf>,
    armed: Option<HeartbeatHandle>,
    last_failure: Option<Instant>,
}

impl SupervisorCtl {
    pub fn absent(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            idle: None,
            path: None,
            armed: None,
            last_failure: None,
        }
    }

    /// Finds the device if one is attached.
    pub fn connect(shared: Arc<Shared>) -> Self {
        let mut me = Self::absent(shared);
        match Supervisor::connect() {
            Ok(Some(sup)) => {
                tracing::info!(path = %sup.path().display(), "supervisor connected");
                me.path = Some(sup.path().to_owned());
                me.idle = Some(sup);
                lock(&me.shared.supervisor).present = true;
                me.shared.bump();
            }
            Ok(None) => tracing::info!("no supervisor attached"),
            Err(e) => tracing::warn!("supervisor discovery: {e}"),
        }
        me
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

    pub fn arm(&mut self) {
        if self.armed.is_some() || self.path.is_none() {
            return;
        }
        if self.last_failure.is_some_and(|t| t.elapsed() < ARM_RETRY) {
            return;
        }
        let sup = match self.idle.take() {
            Some(s) => Ok(s),
            None => match &self.path {
                Some(p) => Supervisor::open(p),
                None => return,
            },
        };
        let armed = sup.and_then(|s| {
            Heartbeat::arm(s, Discovery::system(), HeartbeatConfig::default())?.spawn()
        });
        match armed {
            Ok(handle) => {
                self.armed = Some(handle);
                self.last_failure = None;
                lock(&self.shared.supervisor).armed = true;
                self.shared.bump();
            }
            Err(e) => {
                tracing::warn!("arming the supervisor: {e}");
                self.last_failure = Some(Instant::now());
            }
        }
    }

    pub fn disarm(&mut self) {
        let Some(handle) = self.armed.take() else {
            return;
        };
        match handle.stop() {
            Ok(mut hb) => {
                if let Err(e) = hb.disarm() {
                    tracing::warn!("disarming the supervisor: {e}");
                }
            }
            Err(e) => tracing::warn!("stopping the supervisor heartbeat: {e}"),
        }
        lock(&self.shared.supervisor).armed = false;
        self.shared.bump();
    }
}
