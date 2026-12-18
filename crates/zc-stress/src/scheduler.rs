// Ported from linux-corecycler src/corecycler/engine/scheduler.py (GPL-3.0-or-later).
//! Single-core tests (sustained, or with the light-load spectrum) and rapid load/idle
//! transitions, composed from the one supervised loop.

use std::path::Path;
use std::slice;
use std::time::{Duration, Instant};

use zc_core::{CoreId, CoreInfo, CoverageReport, StressSpec};

use crate::backend::{StressBackend, StressConfig};
use crate::execution::{Batch, Lane, LaneVerdict, TestCtx, Timings, WatchEnd, supervise, watch};
use crate::runner::Outcome;

/// Spectrum phases inside `total`: (sustained, load/idle bursts, idle watch). Upstream ran
/// the sustained slot, then bursts for a third of it, then a 15 s idle watch; here the
/// three fit the request's duration (zc-core: no run beyond `duration`) in the same
/// proportions.
pub(crate) fn spectrum_split(total: Duration, t: &Timings) -> (Duration, Duration, Duration) {
    let idle = t.spectrum_idle.min(total / 4);
    let rest = total.saturating_sub(idle);
    let bursts = rest / 4;
    (rest.saturating_sub(bursts), bursts, idle)
}

/// One launch on one lane: its verdict, and how much of the tool's test set it ran.
fn one_lane(
    ctx: &mut TestCtx<'_>,
    backend: &dyn StressBackend,
    lane: &Lane,
    cfg: StressConfig,
    (duration, cover): (Duration, Option<Duration>),
    phase: &str,
) -> (Option<LaneVerdict>, Option<CoverageReport>) {
    let config = move |_: &Lane| cfg;
    let batch = Batch {
        backend,
        lanes: slice::from_ref(lane),
        config: &config,
        duration,
        cover,
        phase,
    };
    let mut end = supervise(ctx, &batch);
    (end.verdicts.remove(&lane.core).flatten(), end.coverage)
}

/// The verdict an unloaded watch charges to `core`.
fn watch_verdict(end: WatchEnd, core: CoreId) -> Option<LaneVerdict> {
    let own = end
        .per_core
        .into_iter()
        .find(|(c, _)| *c == core)
        .map(|(_, v)| v);
    own.or(end.test_level)
}

/// One core, one process on all of its SMT siblings; `spectrum` adds load bursts and the
/// idle stability watch after a sustained pass. `cover`: the cap of a full pass (sustained
/// only). The coverage is the sustained launch's.
#[allow(clippy::too_many_arguments)]
pub(crate) fn single(
    ctx: &mut TestCtx<'_>,
    backend: &dyn StressBackend,
    core: &CoreInfo,
    spec: &StressSpec,
    spectrum: bool,
    duration: Duration,
    cover: Option<Duration>,
    work_root: &Path,
) -> Outcome {
    let env = ctx.env;
    let timings = &env.timings;
    let lane = Lane {
        core: core.id,
        cpus: core.cpus.clone(),
        work_dir: work_root.join(format!("core{}", core.id.0)),
    };
    let cfg = StressConfig::of(spec, lane.cpus.len(), None, ctx.power_plan);
    let (sustained, bursts, idle) = if spectrum {
        spectrum_split(duration, timings)
    } else {
        (duration, Duration::ZERO, Duration::ZERO)
    };
    let cover = cover.filter(|_| !spectrum);
    let (mut verdict, coverage) = one_lane(ctx, backend, &lane, cfg, (sustained, cover), "stress");
    if spectrum && verdict == Some(LaneVerdict::Pass) {
        verdict = if ctx.halted() {
            None
        } else {
            variable_load(ctx, backend, &lane, cfg, bursts)
        };
    }
    if spectrum && verdict == Some(LaneVerdict::Pass) {
        verdict = if ctx.halted() {
            None
        } else {
            let end = watch(ctx, idle, timings.idle_poll, "idle stability", true);
            match watch_verdict(end, lane.core) {
                Some(failed) => Some(failed),
                None if ctx.halted() => None,
                None => Some(LaneVerdict::Pass),
            }
        };
    }
    backend.cleanup(
        &lane.work_dir,
        verdict.as_ref().is_some_and(|v| *v != LaneVerdict::Pass),
    );
    let mut out = Outcome {
        coverage,
        ..Outcome::default()
    };
    if let Some(verdict) = verdict {
        out.per_core.insert(core.id, verdict);
    }
    out
}

/// Alternate load bursts (a fresh launch each) and idle watches until `total` is spent.
fn variable_load(
    ctx: &mut TestCtx<'_>,
    backend: &dyn StressBackend,
    lane: &Lane,
    cfg: StressConfig,
    total: Duration,
) -> Option<LaneVerdict> {
    let env = ctx.env;
    let timings = &env.timings;
    let deadline = Instant::now() + total;
    let (mut load_on, mut loaded) = (true, false);
    while !ctx.halted() {
        let segment = timings
            .spectrum_burst
            .min(deadline.saturating_duration_since(Instant::now()));
        if segment.is_zero() {
            break;
        }
        // A remainder too short for the tool to start is watched idle instead.
        if load_on && (!loaded || segment >= timings.min_load) {
            loaded = true;
            let verdict = one_lane(ctx, backend, lane, cfg, (segment, None), "variable load").0?;
            if verdict != LaneVerdict::Pass {
                return Some(verdict);
            }
        } else {
            let end = watch(ctx, segment, timings.idle_poll, "idle transition", true);
            if let Some(failed) = watch_verdict(end, lane.core) {
                return Some(failed);
            }
        }
        load_on = !load_on;
    }
    (!ctx.halted()).then_some(LaneVerdict::Pass)
}

/// Rapid load/idle cycling across `cores`: all load at once (one single-thread process on
/// each core's first SMT sibling, as upstream), then all idle. Deviation: upstream ran one
/// multi-threaded process across the cores, so a failure could not name its core; one
/// lane per core keeps the load shape and attributes failures.
pub(crate) fn transitions(
    ctx: &mut TestCtx<'_>,
    backend: &dyn StressBackend,
    cores: &[&CoreInfo],
    spec: &StressSpec,
    total: Duration,
    work_root: &Path,
) -> Outcome {
    let env = ctx.env;
    let timings = &env.timings;
    let lanes: Vec<Lane> = cores
        .iter()
        .filter_map(|c| {
            Some(Lane {
                core: c.id,
                cpus: vec![*c.cpus.first()?],
                work_dir: work_root
                    .join("transitions")
                    .join(format!("core{}", c.id.0)),
            })
        })
        .collect();
    let power_plan = ctx.power_plan;
    let config = |_: &Lane| StressConfig::of(spec, 1, None, power_plan);
    let start = Instant::now();
    let mut out = Outcome::default();
    let mut cycle = 0u32;
    while !ctx.halted() {
        let left = total.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        cycle += 1;
        let phase = format!("rapid transition cycle {cycle}");
        let load = timings.transition_load.min(left);
        // A remainder too short for the tool to start stays idle (and is watched below).
        if cycle == 1 || load >= timings.min_load {
            let batch = Batch {
                backend,
                lanes: &lanes,
                config: &config,
                duration: load,
                cover: None,
                phase: &phase,
            };
            for (core, verdict) in supervise(ctx, &batch).verdicts {
                if let Some(failed) = verdict.filter(|v| *v != LaneVerdict::Pass) {
                    out.per_core.insert(core, failed.context(&phase));
                }
            }
        }
        let left = total.saturating_sub(start.elapsed());
        if !out.per_core.is_empty() || ctx.halted() || left.is_zero() {
            break;
        }
        let idle_phase = format!("idle phase of {phase}");
        let end = watch(
            ctx,
            timings.transition_idle.min(left),
            timings.idle_poll,
            &idle_phase,
            true,
        );
        if !end.clean() {
            out.absorb(end);
            break;
        }
    }
    if out.is_clean() && !ctx.halted() {
        out.per_core
            .extend(lanes.iter().map(|l| (l.core, LaneVerdict::Pass)));
    }
    for lane in &lanes {
        let failed = out
            .per_core
            .get(&lane.core)
            .is_some_and(|v| *v != LaneVerdict::Pass);
        backend.cleanup(&lane.work_dir, failed);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrum_phases_fill_the_duration_in_upstream_proportions() {
        let t = Timings::default();
        // A 60 s upstream slot ran 60 + 20 + 15 s: the same request is 95 s here.
        let (sustained, bursts, idle) = spectrum_split(Duration::from_secs(95), &t);
        assert_eq!(
            (sustained, bursts, idle),
            (
                Duration::from_secs(60),
                Duration::from_secs(20),
                Duration::from_secs(15)
            )
        );
        for secs in [1, 8, 30, 600] {
            let total = Duration::from_secs(secs);
            let (s, b, i) = spectrum_split(total, &t);
            assert_eq!(s + b + i, total, "{secs}s");
            assert!(s >= b && i <= total / 4, "{secs}s");
        }
    }
}
