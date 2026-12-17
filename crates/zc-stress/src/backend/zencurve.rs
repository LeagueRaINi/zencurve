//! zencurve's own workload, `zc-torture`: bursts and idles instead of a sustained load,
//! every result checked against an answer embedded in the binary. In benchmark mode
//! ([`Zencurve::bench`]) the same tool runs its kernels without a pause and measures its
//! throughput.
//!
//! The ported backends are judged from the prose of tools written for people. This one
//! speaks a line protocol (`zc_torture::protocol`) and ends with exit codes of its own, so
//! the judgement is a table. Like the others it runs until the runner stops it at the
//! deadline; it answers the runner's SIGTERM with a summary, and only that summary is a
//! pass (DESIGN.md I5):
//!
//! | What the run left behind | Outcome |
//! |---|---|
//! | a `fault` record, or the fault exit code | `Computation`, naming thread and kernel |
//! | death by an instability signal | `Crashed` |
//! | a line that is not a record | `Apparatus` |
//! | a `stall` record, or the stall exit code | `Apparatus` |
//! | the error exit code before the start line (bad arguments, not the lane's CPUs) | `Unavailable` |
//! | the error exit code after it (a worker lost its CPU) | `Apparatus` |
//! | the summary of a clean run that covered the lane as scheduled | `Pass` |
//! | a clean run whose lone wakes never came out of the core's deepest idle state, or under `high_performance` never ran at its top clock | `Apparatus` |
//! | anything else: killed without a summary, a summary that proves nothing, another exit code | `Apparatus` |
//!
//! A summary proves a clean run when it ends a run stopped by a signal (or at its own
//! duration) without a fault, the run covered as many CPUs as the lane has, every one of
//! them verified blocks and completed bursts, and no CPU and no pattern dropped more of
//! its schedule than [`MAX_SKIPPED_SHARE`]. In benchmark mode the run must also end with a
//! `bench` record that gives every CPU a throughput, none far below the best.
//!
//! The `wake` pattern tests one moment: a core alone, woken from its deepest idle state
//! straight to its highest clock. A run that never produced that moment did not test it,
//! whatever else it did: once it has [`WAKE_JUDGED_FROM`] wake bursts, at least one of
//! them must have followed a sleep in the deepest idle state, where the kernel has idle
//! states to watch, and under the `high_performance` plan at least one must have reached
//! 97 % of the highest clock any burst of the run reached (APERF, or the work rate where
//! APERF cannot be read). A machine without a cpuidle driver (a VM) has no deepest state
//! to leave, and the log says that waking from deep idle was not tested. Under `balanced`
//! the clock ramps after a wake and a burst of microseconds may end before it is up: the
//! log reports what the wake bursts reached, the verdict does not depend on it.
//!
//! Every lane of one test follows the same schedule: the backend hands each launch its
//! seed and the instant the schedule began ([`Zencurve::new`]), and the tool joins the
//! schedule where it is. Launched one process per core, the cores still wake together in
//! the phases that say so (the whole package stepping from idle to load at once), and a
//! lane relaunched within a test goes on where the schedule is instead of repeating its
//! first seconds.
//!
//! The runner has the last word on runs it did not stop itself: a `Pass` that ended
//! before the deadline becomes "exited on its own", and an end inside the startup window
//! without evidence against the core is a tool that never worked (`Startup`), as for
//! every backend.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zc_core::PowerPlan;
use zc_torture::protocol::{
    EXIT_CLEAN, EXIT_FAULT, EXIT_INTERNAL, EXIT_STALL, EXIT_STOPPED, Fault, Reason, Record,
};
use zc_torture::run::monotonic_ns;

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};

/// A CPU or a pattern that dropped more than one step in this many (beyond
/// [`SKIP_ALLOWANCE`]) was not tested as scheduled: the run is no pass.
///
/// The tool drops a step when its worker comes to it too late. The WSL builder (a VM, 16
/// workers) drops 0.1 to 0.7 % of a CPU's steps; runs that were frozen for most of their
/// time or shared a CPU with another load dropped 40 to 80 %. A quarter lies far from
/// both, on the side of not refusing a healthy machine: real hardware has yet to show its
/// own rate.
pub const MAX_SKIPPED_SHARE: u64 = 4;
/// Steps a CPU or a pattern may drop whatever its share: a short run has few steps.
pub const SKIP_ALLOWANCE: u64 = 4;
/// Wake bursts a run must have had before it is judged by the clock and the idle state
/// they reached: a load segment of a few seconds may hold only a handful.
pub const WAKE_JUDGED_FROM: u64 = 20;
/// Benchmark mode: a CPU below this share of the best CPU's throughput in the same run
/// was held back by something else than its clock, and the run is not a measurement.
pub const MIN_RATE_SHARE: f64 = 0.5;
/// Runs at least this long have their timing logged for everyone to see; shorter ones
/// (the load segments of spectrum and transition tests) only for who asks.
const LOGGED_FROM: u64 = 60_000;

/// What the backend remembers about a lane between its launch and its judgement.
#[derive(Debug, Clone, Copy)]
struct LaneNote {
    /// The CPUs the lane was launched on.
    threads: usize,
    /// The test's power plan: whether a wake must reach the top clock.
    plan: PowerPlan,
    /// Benchmark mode: verified blocks per second, once the lane's run was judged a pass.
    rate: Option<f64>,
}

#[derive(Debug)]
pub struct Zencurve {
    binary: PathBuf,
    /// The schedule of every launch: its seed, and when it began (`monotonic_ns`).
    seed: u64,
    origin_ns: u64,
    /// Benchmark mode: the warm-up the tool excludes from its measurement.
    bench: Option<Duration>,
    /// By work directory. The tool's output alone cannot say whether it covered the lane.
    lanes: Mutex<BTreeMap<PathBuf, LaneNote>>,
}

impl Zencurve {
    /// `binary`: the `zc-torture` executable. A new schedule begins now, seeded from the
    /// clock: every launch through this backend joins it.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH);
        Self {
            binary: binary.into(),
            seed: clock.map_or(0, |since| since.as_nanos() as u64),
            origin_ns: monotonic_ns(),
            bench: None,
            lanes: Mutex::default(),
        }
    }

    /// Benchmark mode: continuous load, measured after `warmup`.
    pub fn bench(binary: impl Into<PathBuf>, warmup: Duration) -> Self {
        Self {
            bench: Some(warmup),
            ..Self::new(binary)
        }
    }

    /// Benchmark mode: the throughput of the lane in `work_dir` (verified blocks per
    /// second, its CPUs together), once its run was judged a pass.
    pub fn rate(&self, work_dir: &Path) -> Option<f64> {
        self.lanes().get(work_dir)?.rate
    }

    fn lanes(&self) -> std::sync::MutexGuard<'_, BTreeMap<PathBuf, LaneNote>> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The parts of a run's output that decide its outcome.
#[derive(Default)]
struct Seen<'a> {
    start: Option<(u64, &'a [u32])>,
    fault: Option<&'a Fault>,
    stalled: Option<u32>,
    error: Option<&'a str>,
    bench: Option<&'a [(u32, u64)]>,
}

impl<'a> Seen<'a> {
    fn of(records: &'a [Record]) -> Self {
        let mut seen = Self::default();
        for record in records {
            match record {
                Record::Start { seed, cpus, .. } => seen.start = Some((*seed, cpus)),
                Record::Fault(fault) => seen.fault = seen.fault.or(Some(fault)),
                Record::Stall { cpu, .. } => seen.stalled = seen.stalled.or(Some(*cpu)),
                Record::Error { message } => seen.error = seen.error.or(Some(message)),
                Record::Bench { rate, .. } => seen.bench = Some(rate),
                Record::Heartbeat { .. }
                | Record::Slow { .. }
                | Record::Pattern { .. }
                | Record::Idle { .. }
                | Record::End { .. } => {}
            }
        }
        seen
    }

    /// `cpu` as people know it: the lane is one core, its CPUs are that core's threads.
    /// (Linux CPU numbers stay out of messages; the verdict names the core.)
    fn thread(&self, cpu: u32) -> String {
        let position = self
            .start
            .and_then(|(_, cpus)| cpus.iter().position(|c| *c == cpu));
        match position {
            Some(index) => format!("thread {} of the core", index + 1),
            None => "a thread of the core".to_owned(),
        }
    }

    fn wrong_result(&self, fault: &Fault) -> String {
        let Fault {
            cpu,
            kernel,
            path,
            seed: block_seed,
            burst,
            block,
            expected,
            actual,
            recheck,
        } = fault;
        let repeat = if recheck == expected {
            "right when computed again".to_owned()
        } else {
            format!("{recheck:016x} when computed again")
        };
        let schedule = self
            .start
            .map_or(String::new(), |(seed, _)| format!(", schedule seed {seed}"));
        format!(
            "zc-torture: wrong result on {} in kernel {kernel} ({path}): expected \
             {expected:016x}, got {actual:016x}, {repeat} (block seed {block_seed}, burst \
             {burst}, block {block}{schedule})",
            self.thread(*cpu)
        )
    }
}

/// How a run kept to its schedule, for the log. The skipped-step rule and the tool's
/// tolerance for a slow wake were set on a virtual machine; these lines are what a real
/// one is judged by, and what says whether its cores reached deep idle at all (a wake
/// from it takes hundreds of microseconds, one from a shallow state a few).
fn log_timing(work_dir: &Path, records: &[Record], plan: Option<PowerPlan>) {
    let Some(Record::End {
        t_ms,
        bursts,
        slow,
        skipped,
        ..
    }) = records.last()
    else {
        return;
    };
    let Some(Record::Start {
        clock,
        deepest,
        sweep_mib,
        sweep_wanted_mib,
        ..
    }) = records.first()
    else {
        return;
    };
    // the tool takes less than it should only when the memory available is short
    let lane = work_dir.file_name().unwrap_or_default().to_string_lossy();
    if sweep_mib < sweep_wanted_mib {
        let table = match sweep_mib {
            0 => "ran without its memory sweep".to_owned(),
            mib => format!("ran its memory sweep on a table of {mib} MiB"),
        };
        tracing::info!(
            "zc-torture in {lane}: memory is short, it {table} instead of \
             {sweep_wanted_mib} MiB (twice the L3); the lanes share a quarter of the \
             available memory"
        );
    }
    let unit = if clock == "aperf" {
        " MHz"
    } else {
        " per mille"
    };
    let total = |counts: &[(u32, u64)]| counts.iter().map(|(_, count)| count).sum::<u64>();
    let mut line = format!(
        "zc-torture in {lane}: {} s, {} bursts, {} steps skipped, {slow} slow bursts, \
         {sweep_mib} MiB sweep table",
        t_ms / 1000,
        total(bursts),
        total(skipped),
    );
    if !judges_top_clock(plan) {
        line.push_str("; balanced plan: the wake bursts' clock is reported, not judged");
    }
    for record in records {
        if let Record::Pattern {
            name,
            bursts,
            skipped,
            late_us,
            late_max_us,
            clocked,
            top,
            deep_top,
            peak,
            probed,
            deep,
            probed_us,
            deep_us,
            ..
        } = record
        {
            let mean = late_us.checked_div(*bursts).unwrap_or(0);
            let _ = write!(
                line,
                "; {name}: {bursts} bursts, {skipped} skipped, begun {mean} us late on \
                 average and {late_max_us} us at worst, {top} of {clocked} measured at the \
                 top clock (best {peak}{unit}, by {clock})"
            );
            if *probed > 0 {
                let share = 100.0 * *deep_us as f64 / (*probed_us).max(1) as f64;
                let _ = write!(
                    line,
                    ", {deep} of {probed} sleeps watched reached {deepest} ({share:.0} % of \
                     their time), {deep_top} bursts at the top clock right after one"
                );
            }
        }
    }
    // where the CPUs' time went, all of them together: the share of the deepest state
    // is what says whether the run tested waking from it
    let mut idle: Vec<(&str, u64)> = Vec::new();
    let mut cpus = 0u64;
    for record in records {
        if let Record::Idle { states, .. } = record {
            cpus += 1;
            for (name, us) in states {
                match idle.iter_mut().find(|(known, _)| known == name) {
                    Some((_, sum)) => *sum += us,
                    None => idle.push((name, *us)),
                }
            }
        }
    }
    let run_us = (t_ms * 1000 * cpus).max(1);
    if idle.is_empty() {
        line.push_str("; no cpuidle states to read: waking from deep idle was not tested");
    }
    for (index, (name, us)) in idle.iter().enumerate() {
        let lead = if index == 0 { "; idle states:" } else { "," };
        let _ = write!(
            line,
            "{lead} {name} {:.1} %",
            100.0 * *us as f64 / run_us as f64
        );
    }
    if *t_ms >= LOGGED_FROM {
        tracing::info!("{line}");
    } else {
        tracing::debug!("{line}");
    }
}

/// Whether a test under `plan` must show a wake at the top clock: only under
/// `high_performance`, which wakes a core straight into it. `None`: a lane the backend
/// was not told about, which proves nothing anyway.
fn judges_top_clock(plan: Option<PowerPlan>) -> bool {
    match plan {
        Some(PowerPlan::HighPerformance) => true,
        Some(PowerPlan::Balanced) | None => false,
    }
}

fn dropped_too_much(bursts: u64, skipped: u64) -> bool {
    skipped > SKIP_ALLOWANCE + (bursts + skipped) / MAX_SKIPPED_SHARE
}

/// The count of `cpu` in a per-CPU list of the protocol.
fn of_cpu(counts: &[(u32, u64)], cpu: u32) -> u64 {
    let own = counts.iter().find(|(c, _)| *c == cpu);
    own.map_or(0, |(_, count)| *count)
}

/// Why the records and the return code do not prove a clean run of the lane noted as
/// `note`, if they do not.
fn unproven(records: &[Record], rc: ReturnCode, note: Option<LaneNote>) -> Option<String> {
    let threads = note.map(|note| note.threads);
    let Some(Record::Start { cpus, deepest, .. }) = records.first() else {
        return Some("no start line".into());
    };
    let Some(Record::End {
        reason,
        bursts,
        blocks,
        faults,
        skipped,
        ..
    }) = records.last()
    else {
        return Some("no final summary".into());
    };
    let clean = match reason {
        Reason::Signal => rc == EXIT_STOPPED || is_killed_by_us(rc),
        Reason::Duration => rc == EXIT_CLEAN,
        Reason::Fault | Reason::Stall | Reason::Error => false,
    };
    if !clean || *faults != 0 {
        return Some(format!(
            "its summary says {} with {faults} faults and it ended with code {rc}",
            reason.name()
        ));
    }
    if threads != Some(cpus.len()) {
        return Some(format!(
            "it ran on {} CPUs, the lane has {}",
            cpus.len(),
            threads.map_or("an unknown number".to_owned(), |n| n.to_string())
        ));
    }
    // A CPU without a verified block or a completed burst was not tested.
    let idle = |cpu: &&u32| of_cpu(blocks, **cpu) == 0 || of_cpu(bursts, **cpu) == 0;
    let untested = cpus.iter().filter(idle).count();
    if untested > 0 {
        return Some(format!(
            "{untested} of its {} threads did no verified work",
            cpus.len()
        ));
    }
    let late = |cpu: &&u32| dropped_too_much(of_cpu(bursts, **cpu), of_cpu(skipped, **cpu));
    if let Some(cpu) = cpus.iter().find(late) {
        return Some(format!(
            "one thread skipped {} of the {} steps of its schedule",
            of_cpu(skipped, *cpu),
            of_cpu(skipped, *cpu) + of_cpu(bursts, *cpu)
        ));
    }
    let dropped = records.iter().find_map(|record| match record {
        Record::Pattern {
            name,
            bursts,
            skipped,
            ..
        } if dropped_too_much(*bursts, *skipped) => Some(format!(
            "{skipped} of the {} steps of the {name} pattern were skipped",
            bursts + skipped
        )),
        Record::Pattern { .. }
        | Record::Start { .. }
        | Record::Heartbeat { .. }
        | Record::Slow { .. }
        | Record::Fault(_)
        | Record::Stall { .. }
        | Record::Error { .. }
        | Record::Bench { .. }
        | Record::Idle { .. }
        | Record::End { .. } => None,
    });
    let top_judged = judges_top_clock(note.map(|note| note.plan));
    dropped.or_else(|| unwoken(records, deepest, top_judged))
}

/// Why the run's lone wakes did not test what they are for, if they did not: none came
/// out of the deepest idle state the CPUs have, or (`top_judged`) none ran at the top
/// clock.
fn unwoken(records: &[Record], deepest: &str, top_judged: bool) -> Option<String> {
    let (bursts, top, deep) = records.iter().find_map(|record| {
        let Record::Pattern {
            name,
            bursts,
            top,
            deep,
            ..
        } = record
        else {
            return None;
        };
        (name == "wake").then_some((*bursts, *top, *deep))
    })?;
    if bursts < WAKE_JUDGED_FROM {
        return None;
    }
    if top_judged && top == 0 {
        return Some(format!(
            "none of its {bursts} wake bursts ran at the core's top clock"
        ));
    }
    // an empty name: a version that did not look; `none`: nothing to look at
    let has_idle_states = !deepest.is_empty() && deepest != "none";
    if has_idle_states && deep == 0 {
        return Some(format!(
            "the core never entered its deepest sleep state ({deepest}) before one of its \
             {bursts} wake bursts"
        ));
    }
    None
}

/// Benchmark mode: the throughput of a clean run on `cpus`, or why it has none.
fn measured(rate: Option<&[(u32, u64)]>, cpus: &[u32]) -> Result<f64, String> {
    let rate = rate.ok_or("it printed no bench record")?;
    let measured: Vec<u32> = rate.iter().map(|(cpu, _)| *cpu).collect();
    let best = rate.iter().map(|(_, r)| *r).max().unwrap_or(0);
    if measured != cpus || best == 0 {
        return Err("its bench record does not cover its CPUs".into());
    }
    let slowest = rate.iter().map(|(_, r)| *r).min().unwrap_or(0);
    if (slowest as f64) < MIN_RATE_SHARE * best as f64 {
        return Err(format!(
            "one thread verified {slowest} blocks per second, another {best}: something \
             else held it back"
        ));
    }
    Ok(rate.iter().map(|(_, r)| *r as f64).sum())
}

impl StressBackend for Zencurve {
    fn name(&self) -> &'static str {
        "zencurve"
    }

    fn prepare(&self, work_dir: &Path, cfg: &StressConfig) -> io::Result<()> {
        std::fs::create_dir_all(work_dir)?;
        let note = LaneNote {
            threads: cfg.threads,
            plan: cfg.power_plan,
            rate: None,
        };
        self.lanes().insert(work_dir.to_path_buf(), note);
        Ok(())
    }

    /// Left to itself `zc-torture` runs on the CPUs of its cpuset until it is stopped. It
    /// is given this backend's schedule to join (the start line names the seed, and a
    /// failure message repeats it), and told how many CPUs the lane has, so that a mask
    /// narrower than the lane is refused instead of tested.
    /// The heartbeat is slowed from 1 s: nobody reads it while the tool runs, and the
    /// runner keeps only the last megabytes of a payload's output, which must still begin
    /// with the start line.
    fn command(&self, cfg: &StressConfig, _work_dir: &Path) -> Result<LaunchSpec, String> {
        let mut args = vec![
            "--heartbeat".to_owned(),
            "5000".to_owned(),
            "--expect-cpus".to_owned(),
            cfg.threads.to_string(),
        ];
        match self.bench {
            Some(warmup) => {
                args.extend(["--bench".to_owned(), "--warmup".to_owned()]);
                args.push(warmup.as_millis().to_string());
            }
            None => {
                args.extend(["--seed".to_owned(), self.seed.to_string()]);
                args.extend(["--origin".to_owned(), self.origin_ns.to_string()]);
            }
        }
        Ok(LaunchSpec {
            program: require_binary("zc-torture", &self.binary)?,
            args: args.into_iter().map(OsString::from).collect(),
            env: Vec::new(),
        })
    }

    fn parse_output(&self, work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed {
        // What can be read counts even when a later line cannot: a fault is a fault.
        let lines = stdout.lines().filter(|line| !line.trim().is_empty());
        let (records, garbage): (Vec<_>, Vec<_>) = lines
            .map(|line| line.parse::<Record>().map_err(|why| (line, why)))
            .partition(Result::is_ok);
        let records: Vec<Record> = records.into_iter().flatten().collect();
        let seen = Seen::of(&records);
        if let Some(fault) = seen.fault {
            return Parsed::Computation(seen.wrong_result(fault));
        }
        if rc == EXIT_FAULT {
            return Parsed::Computation(
                "zc-torture ended with its wrong-result code; the line that names the result is missing"
                    .into(),
            );
        }
        if let Some((signal, name)) = crash_signal(rc) {
            return Parsed::Crashed {
                signal,
                message: format!("zc-torture crashed with {name} (exit {rc})"),
            };
        }
        if let Some(Err((line, why))) = garbage.first() {
            return Parsed::Apparatus(format!(
                "zc-torture output is not parsable ({why} in {line:?}): no verdict"
            ));
        }
        if let Some(cpu) = seen.stalled {
            return Parsed::Apparatus(format!(
                "zc-torture: the worker on {} stopped making progress",
                seen.thread(cpu)
            ));
        }
        if rc == EXIT_STALL {
            return Parsed::Apparatus(
                "zc-torture ended with its stall code; the line that names the worker is missing"
                    .into(),
            );
        }
        if rc == EXIT_INTERNAL {
            let why = seen
                .error
                .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
                .unwrap_or("it did not say why");
            if seen.start.is_none() {
                return Parsed::Unavailable(format!(
                    "zc-torture could not run ({}): verdict unavailable",
                    why.trim()
                ));
            }
            // It ran and then lost its footing (a worker's CPU went away): the machine's
            // doing, and its words name Linux CPUs, so they go to the log only.
            tracing::warn!("zc-torture gave up after its start: {}", why.trim());
            return Parsed::Apparatus(
                "zc-torture stopped with an internal error while running: no verdict".into(),
            );
        }
        let note = self.lanes().get(work_dir).copied();
        if self.bench.is_none() {
            log_timing(work_dir, &records, note.map(|note| note.plan));
        }
        if let Some(why) = unproven(&records, rc, note) {
            let ended = if is_killed_by_us(rc) {
                "was killed"
            } else {
                "ended"
            };
            return Parsed::Apparatus(format!(
                "zc-torture {ended} (code {rc}) without proof of a clean run ({why})"
            ));
        }
        if self.bench.is_some() {
            let cpus = seen.start.map_or(&[][..], |(_, cpus)| cpus);
            match measured(seen.bench, cpus) {
                Ok(rate) => {
                    if let Some(note) = self.lanes().get_mut(work_dir) {
                        note.rate = Some(rate);
                    }
                }
                Err(why) => {
                    return Parsed::Apparatus(format!(
                        "zc-torture ran clean but measured nothing usable ({why})"
                    ));
                }
            }
        }
        Parsed::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zc_core::{FftPreset, StressMode};

    /// The records as `zc-torture` prints them.
    fn printed(records: &[Record]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    /// Real 0.1.0 runs in the WSL builder: on CPUs 6-7, stopped by SIGTERM after 3 s; on
    /// CPU 6 with `--seed 7 --inject-fault aes@4000`; on CPUs 6-7 with `--bench --warmup
    /// 1000`, stopped by SIGTERM after 4 s.
    const SIGTERM: &str = include_str!("../../tests/fixtures/zc-torture-0.1.0-sigterm.stdout.txt");
    const FAULT: &str = include_str!("../../tests/fixtures/zc-torture-0.1.0-fault.stdout.txt");
    const BENCH: &str = include_str!("../../tests/fixtures/zc-torture-0.1.0-bench.stdout.txt");

    #[derive(Debug, PartialEq)]
    enum Kind {
        Pass,
        Computation,
        Crashed(i32),
        Unavailable,
        Apparatus,
    }

    fn kind(parsed: &Parsed) -> Kind {
        match parsed {
            Parsed::Pass => Kind::Pass,
            Parsed::Computation(_) => Kind::Computation,
            Parsed::Crashed { signal, .. } => Kind::Crashed(*signal),
            Parsed::Unavailable(_) => Kind::Unavailable,
            // this backend names no exit "unexplained"
            Parsed::Exited { .. } | Parsed::Apparatus(_) => Kind::Apparatus,
        }
    }

    /// `backend` judging the output of a lane with `threads` CPUs tested under `plan`,
    /// and the rate it then has for the lane.
    fn judged_under(
        plan: PowerPlan,
        backend: &Zencurve,
        threads: usize,
        stdout: &str,
        rc: ReturnCode,
    ) -> (Parsed, Option<f64>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StressConfig {
            mode: StressMode::Sse,
            fft: FftPreset::Small,
            threads,
            memory_mb: None,
            power_plan: plan,
        };
        backend.prepare(dir.path(), &cfg).expect("prepare");
        let parsed = backend.parse_output(dir.path(), stdout, "", rc);
        (parsed, backend.rate(dir.path()))
    }

    fn judged(
        backend: &Zencurve,
        threads: usize,
        stdout: &str,
        rc: ReturnCode,
    ) -> (Parsed, Option<f64>) {
        judged_under(PowerPlan::HighPerformance, backend, threads, stdout, rc)
    }

    fn judge(backend: &Zencurve, threads: usize, stdout: &str, rc: ReturnCode) -> Parsed {
        judged(backend, threads, stdout, rc).0
    }

    fn without(output: &str, kind: &str) -> String {
        let kept = output.lines().filter(|line| !line.starts_with(kind));
        kept.map(|line| format!("{line}\n")).collect()
    }

    /// `output` with its last line replaced by a summary of the given counts.
    fn ending(output: &str, bursts: [u64; 2], skipped: [u64; 2], faults: u64) -> String {
        let per_cpu = |counts: [u64; 2]| vec![(6, counts[0]), (7, counts[1])];
        let end = Record::End {
            reason: Reason::Signal,
            t_ms: 3000,
            bursts: per_cpu(bursts),
            blocks: per_cpu(bursts),
            faults,
            slow: 0,
            skipped: per_cpu(skipped),
            cpu_ms: 900,
        };
        format!("{}{end}\n", without(output, "zct end"))
    }

    #[test]
    fn real_output_and_return_code_map_to_one_outcome() {
        // the run without its last line: it was killed before it could summarise
        let unfinished = without(SIGTERM, "zct end");
        let start = SIGTERM.lines().next().unwrap_or_default();
        let stall = printed(&[Record::Stall {
            cpu: 7,
            silent_ms: 10_000,
        }]);
        let error = |message: &str| {
            printed(&[Record::Error {
                message: message.into(),
            }])
        };
        let boot_skipped = |skipped: u64| {
            let line = SIGTERM
                .lines()
                .find(|line| line.starts_with("zct pattern name=boot"))
                .unwrap_or_default();
            SIGTERM.replace(
                line,
                &line.replace("skipped=0", &format!("skipped={skipped}")),
            )
        };
        // the run with its wake bursts' evidence replaced, on a machine whose deepest
        // idle state is `deepest`
        let woken = |bursts: u64, top: u64, deep: u64, deepest: &str| {
            let line = SIGTERM
                .lines()
                .find(|line| line.starts_with("zct pattern name=wake"))
                .expect("the fixture has a wake record");
            let wake = Record::Pattern {
                name: "wake".into(),
                bursts,
                skipped: 0,
                late_us: 0,
                late_max_us: 0,
                burst_us: 0,
                expected_us: 0,
                spin_us: 0,
                sleep_us: 0,
                clocked: bursts,
                top,
                deep_top: top.min(deep),
                peak: 5750,
                probed: bursts,
                deep,
                probed_us: 0,
                deep_us: 0,
            };
            let start = SIGTERM.lines().next().unwrap_or_default();
            let start_there = start.replace("deepest=none", &format!("deepest={deepest}"));
            SIGTERM
                .replace(line, &wake.to_string())
                .replace(start, &start_there)
        };
        let cases: Vec<(String, ReturnCode, Kind)> = vec![
            // stopped by the runner: its own exit code, or the kill arrived as it left
            (SIGTERM.into(), EXIT_STOPPED, Kind::Pass),
            (SIGTERM.into(), -9, Kind::Pass),
            // the summary of a stopped run under the code of a completed one, or of none
            (SIGTERM.into(), EXIT_CLEAN, Kind::Apparatus),
            (SIGTERM.into(), 1, Kind::Apparatus),
            // killed by the runner without a summary: nothing proves the run clean
            (unfinished.clone(), -15, Kind::Apparatus),
            (unfinished.clone(), -9, Kind::Apparatus),
            (unfinished.clone(), EXIT_STOPPED, Kind::Apparatus),
            (String::new(), EXIT_STOPPED, Kind::Apparatus),
            // a summary that proves nothing: a CPU without work, a fault count
            (
                ending(SIGTERM, [500, 0], [0, 0], 0),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            (
                ending(SIGTERM, [500, 400], [0, 0], 1),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            // a run that dropped its schedule: frozen, or one CPU taken by something else
            (
                ending(SIGTERM, [500, 400], [100, 90], 0),
                EXIT_STOPPED,
                Kind::Pass,
            ),
            (
                ending(SIGTERM, [500, 100], [0, 400], 0),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            (
                ending(SIGTERM, [200, 200], [650, 650], 0),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            // few steps, few dropped: a short run is not refused for one late burst
            (ending(SIGTERM, [3, 3], [2, 0], 0), EXIT_STOPPED, Kind::Pass),
            // one pattern lost while the others ran
            (boot_skipped(4), EXIT_STOPPED, Kind::Pass),
            (boot_skipped(400), EXIT_STOPPED, Kind::Apparatus),
            // lone wakes that never reached the top clock or never left deep idle did not
            // test what they are for; a VM has no idle state to leave, a short run few wakes
            (woken(300, 40, 100, "C3"), EXIT_STOPPED, Kind::Pass),
            (woken(300, 0, 100, "C3"), EXIT_STOPPED, Kind::Apparatus),
            (woken(300, 40, 0, "C3"), EXIT_STOPPED, Kind::Apparatus),
            (woken(300, 40, 0, "none"), EXIT_STOPPED, Kind::Pass),
            (woken(300, 0, 0, "none"), EXIT_STOPPED, Kind::Apparatus),
            (woken(10, 0, 0, "C3"), EXIT_STOPPED, Kind::Pass),
            // a wrong result is one whatever happened after it
            (FAULT.into(), EXIT_FAULT, Kind::Computation),
            (FAULT.into(), -11, Kind::Computation),
            (format!("{FAULT}torn li"), -9, Kind::Computation),
            (unfinished.clone(), EXIT_FAULT, Kind::Computation),
            // death by signal; a torn last line does not hide it
            (unfinished.clone(), -11, Kind::Crashed(11)),
            (unfinished.clone(), -7, Kind::Crashed(7)),
            (format!("{unfinished}zct hb seq=9 t_"), -4, Kind::Crashed(4)),
            (String::new(), 134, Kind::Crashed(6)),
            // anything on stdout that is not a record
            (format!("hello\n{SIGTERM}"), EXIT_STOPPED, Kind::Apparatus),
            (
                SIGTERM.replace("zct hb seq=2", "zct hb seq=two"),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            (format!("{unfinished}{stall}"), EXIT_STALL, Kind::Apparatus),
            (unfinished.clone(), EXIT_STALL, Kind::Apparatus),
            // refused to start: the environment; gave up while running: the apparatus
            (
                error("unknown option --frob"),
                EXIT_INTERNAL,
                Kind::Unavailable,
            ),
            (String::new(), EXIT_INTERNAL, Kind::Unavailable),
            (
                format!(
                    "{start}\n{}",
                    error("the worker pinned to CPU 7 runs on CPU 6")
                ),
                EXIT_INTERNAL,
                Kind::Apparatus,
            ),
            (String::new(), 0, Kind::Apparatus),
            (unfinished, 127, Kind::Apparatus),
        ];
        let backend = Zencurve::new("/usr/bin/zc-torture");
        for (n, (stdout, rc, want)) in cases.into_iter().enumerate() {
            let got = judge(&backend, 2, &stdout, rc);
            assert_eq!(kind(&got), want, "case {n}, rc {rc}: {got:?}");
        }
        // under balanced a wake ramps: its clock is not judged, its idle state still is
        for (stdout, want) in [
            (woken(300, 0, 100, "C3"), Kind::Pass),
            (woken(300, 40, 0, "C3"), Kind::Apparatus),
        ] {
            let balanced = PowerPlan::Balanced;
            let (got, _) = judged_under(balanced, &backend, 2, &stdout, EXIT_STOPPED);
            assert_eq!(kind(&got), want, "balanced: {got:?}");
        }
        // the same clean run is no pass for a lane it did not cover
        for threads in [1, 4] {
            let got = judge(&backend, threads, SIGTERM, EXIT_STOPPED);
            assert_eq!(kind(&got), Kind::Apparatus, "{threads} threads: {got:?}");
        }
    }

    #[test]
    fn a_wrong_result_names_the_thread_and_the_kernel_but_no_linux_cpu() {
        let backend = Zencurve::new("/usr/bin/zc-torture");
        let Parsed::Computation(message) = judge(&backend, 1, FAULT, EXIT_FAULT) else {
            panic!("not a wrong result");
        };
        for part in [
            "on thread 1 of the core",
            "kernel aes",
            "right when computed again",
            "schedule seed 7",
        ] {
            assert!(message.contains(part), "{part:?} missing in {message:?}");
        }
        assert!(!message.contains("CPU"), "{message:?}");
    }

    #[test]
    fn a_benchmark_run_is_a_pass_only_with_a_usable_measurement() {
        let rates = |rate: &[(u32, u64)]| {
            let record = Record::Bench {
                warmup_ms: 1000,
                window_us: rate.iter().map(|(cpu, _)| (*cpu, 3_000_000)).collect(),
                rate: rate.to_vec(),
            };
            let line = BENCH
                .lines()
                .find(|line| line.starts_with("zct bench"))
                .expect("the fixture has a bench record");
            BENCH.replace(line, &record.to_string())
        };
        let cases: [(String, ReturnCode, Option<f64>); 8] = [
            (
                rates(&[(6, 100_000), (7, 80_000)]),
                EXIT_STOPPED,
                Some(180_000.0),
            ),
            // stopped before the warm-up was over, or not in benchmark mode at all
            (without(BENCH, "zct bench"), EXIT_STOPPED, None),
            (SIGTERM.into(), EXIT_STOPPED, None),
            // a CPU without a rate, a CPU held back
            (rates(&[(6, 100_000)]), EXIT_STOPPED, None),
            (rates(&[(6, 100_000), (7, 0)]), EXIT_STOPPED, None),
            (rates(&[(6, 100_000), (7, 40_000)]), EXIT_STOPPED, None),
            // a measurement never excuses how the run ended
            (BENCH.into(), EXIT_FAULT, None),
            (BENCH.into(), -11, None),
        ];
        let backend = Zencurve::bench("/usr/bin/zc-torture", Duration::from_secs(1));
        for (n, (stdout, rc, want)) in cases.into_iter().enumerate() {
            let (got, rate) = judged(&backend, 2, &stdout, rc);
            assert_eq!(got == Parsed::Pass, want.is_some(), "case {n}: {got:?}");
            assert_eq!(rate, want, "case {n}");
        }
        // the real run as it was printed
        let (got, rate) = judged(&backend, 2, BENCH, EXIT_STOPPED);
        assert_eq!(got, Parsed::Pass);
        assert!(rate.is_some_and(|rate| rate > 10_000.0), "{rate:?}");
        // the schedule mode never has a rate, whatever the tool printed
        let plain = Zencurve::new("/usr/bin/zc-torture");
        assert_eq!(judged(&plain, 2, BENCH, EXIT_STOPPED), (Parsed::Pass, None));
    }
}
