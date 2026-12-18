// Ported from linux-corecycler src/corecycler/engine/parallel.py (GPL-3.0-or-later).
//! Simultaneous per-core stress: one pinned process per core, all at once, a verdict per
//! core. A failure on any lane stops the batch and is charged to exactly that core; lanes
//! without a verdict when the batch stops stay absent instead of being invented.

use std::path::{Path, PathBuf};
use std::time::Duration;

use zc_core::{CoreId, CoreInfo, StressSpec};

use crate::backend::{StressBackend, StressConfig};
use crate::execution::{Batch, Lane, LaneVerdict, TestCtx, supervise};
use crate::runner::Outcome;

/// The work directory of `core`'s lane under `work_root`.
pub(crate) fn lane_dir(work_root: &Path, core: CoreId) -> PathBuf {
    work_root.join(format!("core{}", core.0))
}

/// `(duration, cover)`: run `duration`, or with `cover` (the cap of a full pass) until every
/// lane finished one pass of its test set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    ctx: &mut TestCtx<'_>,
    backend: &dyn StressBackend,
    cores: &[&CoreInfo],
    spec: &StressSpec,
    memory_mb: Option<u32>,
    (duration, cover): (Duration, Option<Duration>),
    work_root: &Path,
    phase: &str,
) -> Outcome {
    let lanes: Vec<Lane> = cores
        .iter()
        .map(|c| Lane {
            core: c.id,
            cpus: c.cpus.clone(),
            work_dir: lane_dir(work_root, c.id),
        })
        .collect();
    let power_plan = ctx.power_plan;
    let config = |lane: &Lane| StressConfig::of(spec, lane.cpus.len(), memory_mb, power_plan);
    let batch = Batch {
        backend,
        lanes: &lanes,
        config: &config,
        duration,
        cover,
        phase,
    };
    let end = supervise(ctx, &batch);
    let mut out = Outcome {
        coverage: end.coverage,
        ..Outcome::default()
    };
    out.per_core.extend(
        end.verdicts
            .into_iter()
            .filter_map(|(core, v)| Some((core, v?))),
    );
    for lane in &lanes {
        let failed = out
            .per_core
            .get(&lane.core)
            .is_some_and(|v| *v != LaneVerdict::Pass);
        backend.cleanup(&lane.work_dir, failed);
    }
    out
}
