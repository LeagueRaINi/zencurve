//! Stress tools: background fetch of the pinned downloads, status rows, readiness.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use zc_stress::backend::stressapptest::DEFAULT_BINARY as STRESSAPPTEST;
use zc_stress::tools::pinned;
use zc_stress::{ToolStatus, Tools};

use crate::shared::Shared;

const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub name: String,
    pub version: String,
    pub state: &'static str,
    pub progress: Option<f64>,
    pub error: Option<String>,
}

fn row(name: &str, version: &str, status: &ToolStatus) -> ToolRow {
    let (state, progress, error) = match status {
        ToolStatus::Missing => ("missing", None, None),
        ToolStatus::Downloading { received, total } => (
            "downloading",
            total
                .filter(|t| *t > 0)
                .map(|t| (*received as f64 / t as f64).clamp(0.0, 1.0)),
            None,
        ),
        ToolStatus::Verifying | ToolStatus::Installing => ("downloading", Some(1.0), None),
        ToolStatus::Verified { .. } => ("verified", None, None),
        ToolStatus::Failed { reason } => ("failed", None, Some(reason.clone())),
    };
    ToolRow {
        name: name.to_owned(),
        version: version.to_owned(),
        state,
        progress,
        error,
    }
}

/// Every tool a session needs: the pinned downloads plus Debian's stressapptest.
pub fn rows(tools: &Tools) -> Vec<ToolRow> {
    let mut out: Vec<ToolRow> = pinned()
        .iter()
        .map(|spec| row(&spec.name, &spec.version, &tools.status(spec)))
        .collect();
    let sat = if Path::new(STRESSAPPTEST).is_file() {
        ToolStatus::Verified {
            path: STRESSAPPTEST.into(),
        }
    } else {
        ToolStatus::Missing
    };
    out.push(row("stressapptest", "system", &sat));
    out
}

pub fn fetching(rows: &[ToolRow]) -> bool {
    rows.iter().any(|r| r.state == "downloading")
}

/// `Err(reason)` unless every tool is verified.
pub fn ready(tools: &Tools) -> Result<(), String> {
    let missing: Vec<String> = rows(tools)
        .into_iter()
        .filter(|r| r.state != "verified")
        .map(|r| format!("{} ({})", r.name, r.error.as_deref().unwrap_or(r.state)))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("stress tools not ready: {}", missing.join(", ")))
    }
}

/// Fetches and verifies the pinned tools; failures retry every minute until verified.
pub fn spawn_fetcher(shared: Arc<Shared>, tools: Arc<Tools>) {
    let spawned = std::thread::Builder::new()
        .name("tools".into())
        .spawn(move || {
            loop {
                let mut all = true;
                for spec in pinned() {
                    let mut progress = |_: &ToolStatus| shared.bump();
                    if let Err(e) = tools.ensure(&spec, &mut progress) {
                        tracing::warn!("fetching {} {}: {e}", spec.name, spec.version);
                        all = false;
                    }
                }
                shared.bump();
                if all || shared.shutdown.is_cancelled() {
                    return;
                }
                std::thread::sleep(RETRY);
            }
        });
    if let Err(e) = spawned {
        tracing::error!("cannot start the tool fetcher: {e}");
    }
}
