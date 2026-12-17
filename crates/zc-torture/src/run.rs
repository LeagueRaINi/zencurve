//! The program: one pinned worker per CPU following the schedule, and a reporter that
//! prints the records, watches the workers and ends the run.
//!
//! The reporter sleeps between heartbeats and wakes for events only: a thread that polled
//! would keep waking a core that the schedule wants deep asleep.

use std::io::{self, Write as _};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::thread::sched_getcpu;
use rustix::time::{ClockId, clock_gettime};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::cpus::{self, Slot};
use crate::kernels::{self, Arena, Path, SweepTable};
use crate::probe::{Aperf, DeepIdle};
use crate::protocol::{EXIT_CLEAN, EXIT_FAULT, EXIT_INTERNAL, Fault, Reason, Record};
use crate::schedule::{Pattern, SPIN_BELOW, Schedule, Step};
use crate::spec::{Kernel, SEEDS, SweepSize, sweep_bytes};

pub const USAGE: &str = "\
usage: zc-torture [options]
  --duration <seconds>         end cleanly after this long (default: run until SIGTERM)
  --seed <n>                   schedule seed (default: from the clock; the start line names it)
  --cpus <list>                use only these CPUs of the affinity mask, e.g. 0,2-3
  --expect-cpus <n>            refuse to run on any other number of CPUs
  --patterns <list>            boot,chatter,ramp,wake (default: all four)
  --origin <ns>                the schedule began at this CLOCK_MONOTONIC time: join it where
                               it is now. Processes started with the same seed and origin
                               follow one schedule together.
  --bench                      benchmark: continuous load, one block of every path in turn
                               (no schedule: --seed and --patterns do not apply); the
                               bench record gives verified blocks per second per CPU
  --warmup <ms>                --bench: excluded from the measurement (default 3000)
  --inject-fault <kernel>@<n>  flip one bit in the result of the n-th block of that kernel
  --inject-stall <n>           the worker that completes the n-th burst stops for good
  --heartbeat <ms>             heartbeat interval (default 1000)
  --stall-timeout <ms>         a worker without progress for this long is a stall (default 10000)
  --self-test                  run every block of every path once and compare, then exit
exit codes: 0 clean at the duration, 10 stopped by a signal, 11 fault, 12 stall, 13 error";

/// Blocks per path at startup; the fastest is the path's calibrated block time.
const CALIBRATION_BLOCKS: u32 = 4;
/// Between the last worker's calibration and the common start of the workers.
const START_DELAY: Duration = Duration::from_millis(2);
/// A burst whose slot is further gone than its own length and this is dropped: running it
/// now would eat the idle that follows.
const LATE_LIMIT: Duration = Duration::from_micros(500);
/// After a long idle a burst may also start late by this fraction of the idle: how long
/// a core takes to wake from deep idle is part of what is tested, not a reason to skip.
const LATE_SHARE_OF_IDLE: u32 = 8;
/// A burst is slow when it took this many times the calibrated time of its blocks and at
/// least `SLOW_EXCESS` more: the first blocks after a deep idle run at a fraction of the
/// calibrated speed by design, and that is not what the `slow` record is for.
const SLOW_RATIO: u32 = 8;
const SLOW_EXCESS: Duration = Duration::from_millis(5);
/// At most one `slow` record per worker in this time; all are counted.
const SLOW_REPORT_EVERY: Duration = Duration::from_secs(1);
/// How long the end of a run waits for every worker to answer the stop. A worker answers
/// after the block it is in or as soon as it is woken; one that does not is not running.
const STOP_PATIENCE: Duration = Duration::from_millis(200);
/// A sleep this long or longer is watched for the deepest idle state (its counters read
/// before and after); a shorter one seldom reaches it.
const IDLE_PROBE_FROM: Duration = Duration::from_micros(500);
/// With APERF, a burst's clock is the fastest it ran over stretches of this length: the
/// clock it reached, not an average that includes a slow start.
const CLOCK_WINDOW: Duration = Duration::from_micros(100);
/// The last stretch of a burst counts from this length on (a burst shorter than one
/// window is measured whole).
const CLOCK_WINDOW_MIN: Duration = Duration::from_micros(20);
/// The top clock of the run, the reference every burst is measured against, is the
/// highest clock held over a window at least this long. A window's error is the skew of
/// its two samples (up to [`SAMPLE_SLACK`]) over its length: a few microseconds are
/// several per cent of a [`CLOCK_WINDOW`] (on real hardware 100 us windows read up to
/// 5937 MHz on a core boosting to 5750, above the 97 % line of every true reading), and
/// under 0.5 % of this. Bursts still count their own clock over short windows: those only
/// make reaching the line easier, never harder.
const REFERENCE_WINDOW: Duration = Duration::from_millis(1);
/// An APERF read (a `pread` of the msr device, the counter read on the CPU itself) takes
/// 1 to 2 us. One that took longer than this was interrupted or preempted, and the time
/// taken halfway through it may be off by half its length: it is read again. With this
/// bound a sample's time is off by at most 2.5 us, a window's length by at most 5 us.
const SAMPLE_SLACK: Duration = Duration::from_micros(5);
/// Reads of APERF before a sample is given up when every one took too long.
const SAMPLE_ATTEMPTS: usize = 3;
/// A burst reached the top clock at this many per cent of the run's top clock (see
/// [`REFERENCE_WINDOW`] and [`top_line`]).
const TOP_PERCENT: u64 = 97;
/// Buckets of the per-pattern histograms of burst clocks, each [`Clock::width`] wide.
const CLOCK_BUCKETS: usize = 2048;
/// All the sweep tables of a test together take at most this share (one in four) of the
/// memory available when a process starts.
const SWEEP_MEMORY_SHARE: u64 = 4;

/// The sweep table for a run on `cpus`. Every lane of a test is a process of its own on
/// CPUs of its own, and none knows the others: each takes the part of the budget that
/// its CPUs are of the online CPUs, so that all lanes together stay within it.
fn sweep_size(cpus: &[u32]) -> SweepSize {
    let online = cpus::online().map_or(0, |all| all.len()).max(cpus.len()) as u64;
    let budget = cpus::mem_available()
        .map(|bytes| bytes / SWEEP_MEMORY_SHARE / online.max(1) * cpus.len() as u64);
    SweepSize::new(cpus::largest_l3(cpus), budget)
}

/// How a burst's clock is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clock {
    /// The cycles the core ran (APERF) over time: MHz.
    Aperf,
    /// Where APERF cannot be read: the time of a block against the fastest time of its
    /// path, in per mille. Memory-bound blocks do not count, their time is the memory's.
    Rate,
}

impl Clock {
    fn name(self) -> &'static str {
        match self {
            Self::Aperf => "aperf",
            Self::Rate => "rate",
        }
    }

    /// Of one histogram bucket: 4 MHz, or one per mille.
    fn width(self) -> u64 {
        match self {
            Self::Aperf => 4,
            Self::Rate => 1,
        }
    }
}

/// The time and the APERF count at one moment. The read is a system call; the time is
/// taken halfway through it, and is off by at most half of [`SAMPLE_SLACK`]: a read that
/// took longer is repeated, and after [`SAMPLE_ATTEMPTS`] such reads there is no sample.
fn sample(aperf: &Aperf) -> Option<(Instant, u64)> {
    (0..SAMPLE_ATTEMPTS).find_map(|_| {
        let before = Instant::now();
        let cycles = aperf.read()?;
        let took = before.elapsed();
        (took <= SAMPLE_SLACK).then(|| (before + took / 2, cycles))
    })
}

/// The lowest clock that counts as the run's top clock: [`TOP_PERCENT`] of the highest
/// clock held over a [`REFERENCE_WINDOW`] (`sustained`). A run that never measured such a
/// window (no burst that long, or a clock by rate, which has no windows) falls back on the
/// highest clock held over a whole [`CLOCK_WINDOW`] (`steady`), noisier but the best it
/// has; 0 (every clocked burst counts) when it measured nothing at all.
fn top_line(sustained: u64, steady: u64) -> u64 {
    let reference = if sustained > 0 { sustained } else { steady };
    (reference * TOP_PERCENT).div_ceil(100)
}

/// The histogram bucket of a burst's clock.
fn bucket(clock: u64, width: u64) -> usize {
    usize::try_from(clock / width).map_or(CLOCK_BUCKETS - 1, |b| b.min(CLOCK_BUCKETS - 1))
}

/// The first bucket wholly at or above `line`: no burst below it counts.
fn first_top(line: u64, width: u64) -> usize {
    usize::try_from(line.div_ceil(width)).unwrap_or(CLOCK_BUCKETS)
}

/// The bursts of a histogram at the top clock: from bucket `first_top` on.
fn reached(histogram: &[AtomicU32], first_top: usize) -> u64 {
    let buckets = histogram.iter().skip(first_top);
    buckets.map(|count| u64::from(count.load(Relaxed))).sum()
}

/// The clock between two samples, in MHz.
fn mhz(from: (Instant, u64), to: (Instant, u64)) -> u64 {
    let ns = nanos(to.0.saturating_duration_since(from.0));
    to.1.saturating_sub(from.1).saturating_mul(1000) / ns.max(1)
}

/// The paths a burst runs, block by block.
#[derive(Debug, Clone, Copy)]
enum Mix {
    One(usize),
    /// Every path of a kernel (an index into `by_kernel`) in turn, from its `first`: the
    /// vector widths, and with them the current the core draws, alternate back to back.
    Widths {
        kernel: usize,
        first: usize,
    },
    /// Two paths in turn: the memory sweep and arithmetic.
    Pair(usize, usize),
}

impl Mix {
    fn path(self, by_kernel: &[Vec<usize>], block: u64) -> usize {
        match self {
            Self::One(path) => path,
            Self::Widths { kernel, first } => {
                let paths = &by_kernel[kernel];
                paths[(first + block as usize) % paths.len()]
            }
            Self::Pair(even, odd) => {
                if block.is_multiple_of(2) {
                    even
                } else {
                    odd
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// `None`: until stopped by a signal.
    pub duration: Option<Duration>,
    pub seed: u64,
    /// `None`: every CPU of the affinity mask.
    pub cpus: Option<Vec<u32>>,
    /// How many CPUs the caller means the run to cover.
    pub expect_cpus: Option<usize>,
    pub patterns: Vec<Pattern>,
    /// When the schedule began, as [`monotonic_ns`]; `None`: when this run begins.
    pub origin: Option<u64>,
    /// Benchmark mode instead of the schedule.
    pub bench: bool,
    /// Benchmark mode: how long the workers run before the measurement begins.
    pub warmup: Duration,
    pub inject_fault: Option<(Kernel, u64)>,
    pub inject_stall: Option<u64>,
    pub heartbeat: Duration,
    pub stall_timeout: Duration,
    pub self_test: bool,
}

impl Options {
    /// The command line after the program name; `Err` says what is wrong with it.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH);
        let mut options = Self {
            duration: None,
            seed: clock.map_or(0, |since| since.as_nanos() as u64),
            cpus: None,
            expect_cpus: None,
            patterns: Pattern::ALL.to_vec(),
            origin: None,
            bench: false,
            warmup: Duration::from_secs(3),
            inject_fault: None,
            inject_stall: None,
            heartbeat: Duration::from_secs(1),
            stall_timeout: Duration::from_secs(10),
            self_test: false,
        };
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            if flag == "--self-test" {
                options.self_test = true;
                continue;
            }
            if flag == "--bench" {
                options.bench = true;
                continue;
            }
            let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
            let bad = || format!("{flag} {value}: not understood");
            let count = || value.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(bad);
            match flag.as_str() {
                "--duration" => {
                    let seconds = value.parse().ok().filter(|s| *s > 0.0).ok_or_else(bad)?;
                    let duration = Duration::try_from_secs_f64(seconds).map_err(|_| bad())?;
                    options.duration = Some(duration);
                }
                "--seed" => options.seed = value.parse().map_err(|_| bad())?,
                "--cpus" => options.cpus = Some(cpus::parse_list(&value).ok_or_else(bad)?),
                "--expect-cpus" => {
                    options.expect_cpus = Some(usize::try_from(count()?).map_err(|_| bad())?);
                }
                "--patterns" => {
                    options.patterns = value
                        .split(',')
                        .map(|name| Pattern::from_name(name).ok_or_else(bad))
                        .collect::<Result<_, _>>()?;
                }
                "--origin" => options.origin = Some(value.parse().map_err(|_| bad())?),
                "--inject-fault" => {
                    let (kernel, nth) = value.split_once('@').ok_or_else(bad)?;
                    let nth = nth.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?;
                    options.inject_fault = Some((Kernel::from_name(kernel).ok_or_else(bad)?, nth));
                }
                "--inject-stall" => options.inject_stall = Some(count()?),
                "--warmup" => {
                    let millis = value.parse().map_err(|_| bad())?;
                    options.warmup = Duration::from_millis(millis);
                }
                "--heartbeat" => options.heartbeat = Duration::from_millis(count()?),
                "--stall-timeout" => {
                    // below a second an idle of the schedule would count as a stall
                    let millis = count().ok().filter(|ms| *ms >= 1000).ok_or_else(bad)?;
                    options.stall_timeout = Duration::from_millis(millis);
                }
                _ => return Err(format!("unknown option {flag}")),
            }
        }
        Ok(options)
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// The machine's monotonic clock (the one `Instant` reads), in nanoseconds: a time that
/// two processes can agree on, for `--origin`.
pub fn monotonic_ns() -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// One record, one `write`.
fn emit(record: &Record) -> bool {
    let line = format!("{record}\n");
    let mut out = io::stdout().lock();
    out.write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .is_ok()
}

/// A run that cannot be carried out: the `error` record and the exit code for it.
pub fn fail(message: &str) -> i32 {
    emit(&Record::Error {
        message: message.to_owned(),
    });
    EXIT_INTERNAL
}

/// Only its own worker writes a counter: a plain load and store, no locked instruction
/// in the worker's loop.
fn bump(counter: &AtomicU64, by: u64) {
    counter.store(counter.load(Relaxed).wrapping_add(by), Relaxed);
}

/// A worker's time in one pattern.
#[derive(Default)]
struct PatternTime {
    bursts: AtomicU64,
    skipped: AtomicU64,
    /// How long after their time the bursts began: the sum and the latest.
    late_ns: AtomicU64,
    late_max_ns: AtomicU64,
    burst_ns: AtomicU64,
    /// The calibrated time of the blocks the bursts ran.
    expected_ns: AtomicU64,
    spin_ns: AtomicU64,
    sleep_ns: AtomicU64,
    /// Bursts whose clock was measured, the highest clock of them held over a whole
    /// [`CLOCK_WINDOW`], and over a whole [`REFERENCE_WINDOW`] (0: none that long).
    clocked: AtomicU64,
    peak: AtomicU64,
    sustained: AtomicU64,
    /// Sleeps watched for the deepest idle state, their length, how many entered it and
    /// the time spent in it.
    probed: AtomicU64,
    probed_ns: AtomicU64,
    deep: AtomicU64,
    deep_us: AtomicU64,
}

/// What a worker tells the reporter without a message; a cache line pair of its own.
#[derive(Default)]
#[repr(align(128))]
struct Counters {
    bursts: AtomicU64,
    blocks: AtomicU64,
    slow: AtomicU64,
    skipped: AtomicU64,
    /// Moves at every verified block and every finished idle: a worker whose count
    /// stands still is not running.
    progress: AtomicU64,
    /// The worker has returned: it answered the stop, or gave up with an event.
    done: AtomicBool,
    /// Benchmark mode: the measured window so far and the blocks verified in it.
    window_ns: AtomicU64,
    window_blocks: AtomicU64,
    patterns: [PatternTime; Pattern::ALL.len()],
    /// Per pattern two histograms of burst clocks, [`CLOCK_BUCKETS`] each: every
    /// measured burst, and those right after a sleep in the deepest idle state. The top
    /// clock is known only at the end.
    clocks: Box<[AtomicU32]>,
}

impl Counters {
    fn new() -> Self {
        let buckets = Pattern::ALL.len() * 2 * CLOCK_BUCKETS;
        Self {
            clocks: (0..buckets).map(|_| AtomicU32::new(0)).collect(),
            ..Self::default()
        }
    }

    fn histogram(&self, pattern: Pattern, after_deep: bool) -> &[AtomicU32] {
        let first = (pattern.index() * 2 + usize::from(after_deep)) * CLOCK_BUCKETS;
        &self.clocks[first..first + CLOCK_BUCKETS]
    }
}

enum Event {
    /// The worker with this index is calibrated.
    Ready(usize),
    Fault(Fault),
    Slow(Record),
    /// The run cannot go on, and it is not the core's doing.
    Failed(String),
    Signal,
}

struct Shared {
    schedule: Schedule,
    /// When the schedule began, if before this run: the workers join it where it is.
    origin: Option<Instant>,
    /// Benchmark mode (its warm-up) instead of the schedule.
    bench: Option<Duration>,
    paths: Vec<Path>,
    /// The `sweep` kernel's table, when the paths include it.
    sweep: Option<Arc<SweepTable>>,
    clock: Clock,
    /// Every CPU has a deepest idle state to watch.
    deep_idle: bool,
    stop: AtomicBool,
    /// When the workers start together: set once every one of them is calibrated.
    start: Mutex<Option<Instant>>,
    started: Condvar,
    inject_fault: Option<(Kernel, u64)>,
    /// Blocks of the kernel named by `inject_fault` so far, all workers.
    injectable_blocks: AtomicU64,
    inject_stall: Option<u64>,
    /// Bursts so far, all workers; counted only for `inject_stall`.
    stallable_bursts: AtomicU64,
    workers: Vec<Counters>,
}

impl Shared {
    fn begin(&self, at: Instant) {
        if let Ok(mut start) = self.start.lock() {
            *start = Some(at);
        }
        self.started.notify_all();
    }

    /// `None` when the run ended before it began.
    fn wait_for_start(&self) -> Option<Instant> {
        let mut start = self.start.lock().ok()?;
        loop {
            if self.stop.load(Relaxed) {
                return None;
            }
            if let Some(at) = *start {
                return Some(at);
            }
            start = self.started.wait(start).ok()?;
        }
    }

    fn halt(&self) {
        self.stop.store(true, Relaxed);
        // taken so that a worker between its check and its wait cannot miss the wake-up
        drop(self.start.lock());
        self.started.notify_all();
    }
}

struct Worker {
    shared: Arc<Shared>,
    /// This worker's place in `shared.workers`.
    index: usize,
    slot: Slot,
    events: Sender<Event>,
    arena: Arena,
    /// Calibrated time of one block of each path.
    block_ns: Vec<u64>,
    /// The paths (indices into `shared.paths`) of each kernel that has any.
    by_kernel: Vec<Vec<usize>>,
    /// What a lone wake runs: the scalar integer and the SSE/AVX2 floating-point paths,
    /// and the memory sweep.
    wake_paths: Vec<usize>,
    sweep_path: Option<usize>,
    /// Bursts started; 0 during calibration.
    bursts: u64,
    last_slow_record: Option<Instant>,
    /// `Clock::Aperf`: this CPU's counter.
    aperf: Option<Aperf>,
    deep_idle: Option<DeepIdle>,
    /// `Clock::Rate`: the fastest a single block of each path ran.
    fastest_ns: Vec<u64>,
}

fn work(shared: Arc<Shared>, index: usize, slot: Slot, events: Sender<Event>) {
    run_worker(Arc::clone(&shared), index, slot, events);
    shared.workers[index].done.store(true, Relaxed);
}

fn run_worker(shared: Arc<Shared>, index: usize, slot: Slot, events: Sender<Event>) {
    if let Err(e) = cpus::pin(slot.cpu) {
        let why = format!("cannot pin a worker to CPU {}: {e}", slot.cpu);
        let _ = events.send(Event::Failed(why));
        return;
    }
    let by_kernel = Kernel::ALL
        .iter()
        .map(|kernel| {
            let of_kernel = |(i, path): (usize, &Path)| (path.kernel == *kernel).then_some(i);
            shared
                .paths
                .iter()
                .enumerate()
                .filter_map(of_kernel)
                .collect()
        })
        .filter(|paths: &Vec<usize>| !paths.is_empty())
        .collect();
    let at_wake = |path: &Path| match path.kernel {
        Kernel::MulDiv | Kernel::Sha => path.name == "scalar",
        Kernel::Fma | Kernel::FDiv => ["scalar", "xmm", "sse2", "avx2"].contains(&path.name),
        Kernel::VInt | Kernel::Aes | Kernel::Clmul | Kernel::Mem | Kernel::Sweep => false,
    };
    let of_paths = |keep: &dyn Fn(&Path) -> bool| -> Vec<usize> {
        let kept = shared.paths.iter().enumerate();
        kept.filter(|(_, path)| keep(path))
            .map(|(i, _)| i)
            .collect()
    };
    let wake_paths = of_paths(&at_wake);
    let sweep_path = of_paths(&|path| path.kernel == Kernel::Sweep)
        .first()
        .copied();
    let aperf = match shared.clock {
        Clock::Aperf => match Aperf::open(slot.cpu) {
            Some(aperf) => Some(aperf),
            None => {
                let why = format!("cannot read the clock counter of CPU {}", slot.cpu);
                let _ = events.send(Event::Failed(why));
                return;
            }
        },
        Clock::Rate => None,
    };
    let mut worker = Worker {
        block_ns: vec![1; shared.paths.len()],
        fastest_ns: vec![u64::MAX; shared.paths.len()],
        deep_idle: shared.deep_idle.then(|| DeepIdle::open(slot.cpu)).flatten(),
        // after the pin: the pages are first touched on this CPU
        arena: Arena::new(shared.sweep.clone()),
        shared,
        index,
        slot,
        events,
        by_kernel,
        wake_paths,
        sweep_path,
        bursts: 0,
        last_slow_record: None,
        aperf,
    };
    if worker.calibrate().is_break() {
        return;
    }
    worker.send(Event::Ready(index));
    if let Some(start) = worker.shared.wait_for_start() {
        let _ = match worker.shared.bench {
            Some(warmup) => worker.bench(start, warmup),
            None => worker.follow(worker.shared.origin.unwrap_or(start), start),
        };
    }
}

impl Worker {
    fn counters(&self) -> &Counters {
        &self.shared.workers[self.index]
    }

    fn send(&self, event: Event) {
        // the reporter outlives every worker; a send can only fail while the process exits
        let _ = self.events.send(event);
    }

    fn stopped(&self) -> ControlFlow<()> {
        if self.shared.stop.load(Relaxed) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Run every path a few times: the results are verified like any other block, the
    /// fastest time of each path is what its bursts are measured against (until a burst
    /// shows a faster one).
    fn calibrate(&mut self) -> ControlFlow<()> {
        for path in 0..self.shared.paths.len() {
            let mut fastest = u64::MAX;
            for seed in 0..CALIBRATION_BLOCKS {
                let started = Instant::now();
                self.block(path, seed, u64::from(seed))?;
                fastest = fastest.min(nanos(started.elapsed()));
                self.stopped()?;
            }
            self.block_ns[path] = fastest.max(1);
            self.fastest_ns[path] = fastest.max(1);
        }
        ControlFlow::Continue(())
    }

    /// Benchmark mode: from `start` on, one block of every path in turn without a pause,
    /// until the run stops. The mix is the same in every run on this machine, so the
    /// rounds completed after the warm-up measure the CPU and nothing else.
    fn bench(&mut self, start: Instant, warmup: Duration) -> ControlFlow<()> {
        thread::sleep(start.saturating_duration_since(Instant::now()));
        let paths = self.shared.paths.len();
        let measured_from = start + warmup;
        // when the window began and the blocks verified before it
        let mut window: Option<(Instant, u64)> = None;
        let (mut seed, mut blocks) = (0u32, 0u64);
        loop {
            self.bursts += 1;
            self.in_place()?;
            for path in 0..paths {
                self.block(path, seed, path as u64)?;
            }
            seed = (seed + 1) % SEEDS;
            blocks += paths as u64;
            let now = Instant::now();
            let counters = self.counters();
            bump(&counters.bursts, 1);
            match window {
                Some((from, before)) => {
                    counters.window_blocks.store(blocks - before, Relaxed);
                    counters.window_ns.store(nanos(now - from), Relaxed);
                }
                None if now >= measured_from => window = Some((now, blocks)),
                None => {}
            }
            self.stall_if_injected();
            self.stopped()?;
        }
    }

    /// Whether the worker still runs on its CPU. The kernel moves a thread whose CPU
    /// goes offline or leaves the cpuset; its work would then be credited to a CPU that
    /// is no longer tested.
    fn in_place(&self) -> ControlFlow<()> {
        let on = sched_getcpu();
        if u32::try_from(on) == Ok(self.slot.cpu) {
            return ControlFlow::Continue(());
        }
        let cpu = self.slot.cpu;
        self.send(Event::Failed(format!(
            "the worker pinned to CPU {cpu} runs on CPU {on}: its CPU left the affinity mask"
        )));
        ControlFlow::Break(())
    }

    /// `--inject-stall`: the worker that completes the n-th burst stops for good.
    fn stall_if_injected(&self) {
        if let Some(nth) = self.shared.inject_stall
            && self.shared.stallable_bursts.fetch_add(1, Relaxed) + 1 == nth
        {
            loop {
                thread::park();
            }
        }
    }

    /// The schedule that began at `origin`, from `joined` on, until the run stops. What
    /// the schedule held before `joined` is not this run's: neither run nor skipped.
    fn follow(&mut self, origin: Instant, joined: Instant) -> ControlFlow<()> {
        let shared = Arc::clone(&self.shared);
        for phase in shared.schedule.phases() {
            let begin = origin + phase.start;
            if begin + phase.len <= joined {
                continue;
            }
            // where the previous step ended, from the start of the phase
            let mut free_from = Duration::ZERO;
            for step in shared.schedule.steps(&phase, self.slot) {
                let at = begin + step.at;
                let idle = step.at.saturating_sub(free_from);
                free_from = step.at + step.burst;
                if at < joined {
                    continue;
                }
                // the deepest idle state's counters before a long sleep
                let watched = self
                    .deep_idle
                    .as_ref()
                    .filter(|_| idle >= IDLE_PROBE_FROM)
                    .and_then(|probe| Some((Instant::now(), probe.read()?)));
                self.idle_until(at, phase.pattern)?;
                let late = Instant::now().saturating_duration_since(at);
                let time = &self.counters().patterns[phase.pattern.index()];
                if late > step.burst.max(LATE_LIMIT).max(idle / LATE_SHARE_OF_IDLE) {
                    bump(&self.counters().skipped, 1);
                    bump(&time.skipped, 1);
                    continue;
                }
                bump(&time.late_ns, nanos(late));
                if nanos(late) > time.late_max_ns.load(Relaxed) {
                    time.late_max_ns.store(nanos(late), Relaxed);
                }
                let after_deep =
                    watched.is_some_and(|(since, before)| self.slept(phase.pattern, since, before));
                self.in_place()?;
                self.burst(&step, phase.pattern, after_deep)?;
            }
            self.idle_until(begin + phase.len, phase.pattern)?;
        }
        ControlFlow::Continue(())
    }

    /// Idle until `deadline`: a short gap spins, a long one sleeps in one piece (waking
    /// in between would keep the core out of its deep idle states). The sleep is a park,
    /// which the end of the run cuts short.
    fn idle_until(&self, deadline: Instant, pattern: Pattern) -> ControlFlow<()> {
        let now = Instant::now();
        let gap = deadline.saturating_duration_since(now);
        let time = &self.counters().patterns[pattern.index()];
        if gap >= SPIN_BELOW {
            let mut left = gap;
            while !left.is_zero() && self.stopped().is_continue() {
                thread::park_timeout(left);
                left = deadline.saturating_duration_since(Instant::now());
            }
            bump(&time.sleep_ns, nanos(now.elapsed()));
        } else if !gap.is_zero() {
            while Instant::now() < deadline {
                for _ in 0..8 {
                    std::hint::spin_loop();
                }
            }
            bump(&time.spin_ns, nanos(now.elapsed()));
        }
        bump(&self.counters().progress, 1);
        self.stopped()
    }

    /// The sleep watched since `since` is over: count it, and whether it reached the
    /// deepest idle state.
    fn slept(&self, pattern: Pattern, since: Instant, before: (u64, u64)) -> bool {
        let Some(after) = self.deep_idle.as_ref().and_then(DeepIdle::read) else {
            return false;
        };
        let time = &self.counters().patterns[pattern.index()];
        let entered = after.0 > before.0;
        bump(&time.probed, 1);
        bump(&time.probed_ns, nanos(since.elapsed()));
        bump(&time.deep, u64::from(entered));
        bump(&time.deep_us, after.1.saturating_sub(before.1));
        entered
    }

    /// What a burst runs. Mostly blocks of one kernel: half of those bursts stay on one
    /// path, the other half change path with every block. A lone wake runs one of its
    /// paths, the memory sweep, or both in turn.
    fn mix(&self, pick: u64, pattern: Pattern) -> Mix {
        if pattern == Pattern::Wake && !self.wake_paths.is_empty() {
            let compute = self.wake_paths[(pick % self.wake_paths.len() as u64) as usize];
            return match (self.sweep_path, (pick >> 8) % 4) {
                (Some(sweep), 0) => Mix::One(sweep),
                (Some(sweep), 1 | 2) => Mix::Pair(sweep, compute),
                _ => Mix::One(compute),
            };
        }
        let kernel = (pick % self.by_kernel.len() as u64) as usize;
        let first = ((pick >> 16) % self.by_kernel[kernel].len() as u64) as usize;
        if (pick >> 8) & 1 == 1 {
            Mix::Widths { kernel, first }
        } else {
            Mix::One(self.by_kernel[kernel][first])
        }
    }

    /// One burst: blocks until the step's time is up, and the highest clock the core ran
    /// them at.
    fn burst(&mut self, step: &Step, pattern: Pattern, after_deep: bool) -> ControlFlow<()> {
        let mix = self.mix(step.pick, pattern);
        let first_seed = (step.pick >> 32) % u64::from(SEEDS);

        self.bursts += 1;
        let started = Instant::now();
        let until = started + step.burst;
        let (mut blocks, mut expected_ns) = (0u64, 0u64);
        let rate = self.shared.clock == Clock::Rate;
        // The start of the current APERF window and of the current reference window, and
        // the burst's highest clock so far: over any window, over whole windows, and over
        // reference windows. A window's error is the time of its reads over its length,
        // so the top clock of the run is taken from the long ones.
        let mut window = self.aperf.as_ref().and_then(sample);
        let mut long = window;
        // A window opened after a block never covers the whole burst, so it gets no
        // exemption from the shortest tail.
        let mut late_window = false;
        let (mut clock, mut steady, mut sustained) = (0, 0, 0);
        let flow = loop {
            let path = mix.path(&self.by_kernel, blocks);
            let seed = ((first_seed + blocks) % u64::from(SEEDS)) as u32;
            let block_started = rate.then(Instant::now);
            if self.block(path, seed, blocks).is_break() {
                break ControlFlow::Break(());
            }
            if let Some(from) = block_started
                && self.shared.paths[path].kernel != Kernel::Sweep
            {
                let ns = nanos(from.elapsed()).max(1);
                let fastest = &mut self.fastest_ns[path];
                *fastest = (*fastest).min(ns);
                clock = clock.max(*fastest * 1000 / ns);
                steady = clock;
            }
            blocks += 1;
            expected_ns += self.block_ns[path];
            if let Some(aperf) = &self.aperf {
                match window {
                    Some(from) if from.0.elapsed() >= CLOCK_WINDOW => {
                        if let Some(to) = sample(aperf) {
                            steady = steady.max(mhz(from, to));
                            clock = clock.max(steady);
                            window = Some(to);
                            if let Some(start) = long
                                && to.0.saturating_duration_since(start.0) >= REFERENCE_WINDOW
                            {
                                sustained = sustained.max(mhz(start, to));
                                long = Some(to);
                            }
                        }
                    }
                    // the burst's first sample was not taken: its windows start here
                    None => {
                        window = sample(aperf);
                        long = window;
                        late_window = true;
                    }
                    Some(_) => {}
                }
            }
            if self.stopped().is_break() || Instant::now() >= until {
                break self.stopped();
            }
        };
        if let (Some(aperf), Some(from)) = (&self.aperf, window)
            && (from.0.elapsed() >= CLOCK_WINDOW_MIN || (clock == 0 && !late_window))
            && let Some(to) = sample(aperf)
        {
            clock = clock.max(mhz(from, to));
            if let Some(start) = long
                && to.0.saturating_duration_since(start.0) >= REFERENCE_WINDOW
            {
                sustained = sustained.max(mhz(start, to));
            }
        }
        let actual = started.elapsed();
        // Calibration at startup has every worker loaded at once. A burst on one path
        // that ran faster than that is the better measure of the path at full speed.
        if let Mix::One(path) = mix
            && blocks >= CALIBRATION_BLOCKS.into()
        {
            self.block_ns[path] = self.block_ns[path].min(nanos(actual) / blocks).max(1);
        }
        let counters = self.counters();
        let time = &counters.patterns[pattern.index()];
        bump(&time.bursts, 1);
        bump(&time.burst_ns, nanos(actual));
        bump(&time.expected_ns, expected_ns);
        bump(&counters.bursts, 1);
        if clock > 0 {
            bump(&time.clocked, 1);
            if steady > time.peak.load(Relaxed) {
                time.peak.store(steady, Relaxed);
            }
            if sustained > time.sustained.load(Relaxed) {
                time.sustained.store(sustained, Relaxed);
            }
            let bucket = bucket(clock, self.shared.clock.width());
            for histogram in [false, true]
                .into_iter()
                .filter(|deep| !deep || after_deep)
                .map(|deep| counters.histogram(pattern, deep))
            {
                let count = &histogram[bucket];
                count.store(count.load(Relaxed).saturating_add(1), Relaxed);
            }
        }
        let expected = Duration::from_nanos(expected_ns);
        if actual > expected.saturating_mul(SLOW_RATIO) && actual - expected > SLOW_EXCESS {
            bump(&counters.slow, 1);
            let now = Instant::now();
            let quiet = |last: Instant| now.duration_since(last) < SLOW_REPORT_EVERY;
            if !self.last_slow_record.is_some_and(quiet) {
                self.last_slow_record = Some(now);
                let path = &self.shared.paths[mix.path(&self.by_kernel, 0)];
                self.send(Event::Slow(Record::Slow {
                    cpu: self.slot.cpu,
                    kernel: path.kernel.name().into(),
                    path: path.name.into(),
                    blocks,
                    expected_us: expected_ns / 1000,
                    actual_us: nanos(actual) / 1000,
                }));
            }
        }
        self.stall_if_injected();
        flow
    }

    /// One block: run it and compare with the embedded answer.
    fn block(&mut self, path: usize, seed: u32, position: u64) -> ControlFlow<()> {
        let path = self.shared.paths[path];
        let mut actual = path.run(&mut self.arena, seed);
        if let Some((kernel, nth)) = self.shared.inject_fault
            && kernel == path.kernel
            && self.shared.injectable_blocks.fetch_add(1, Relaxed) + 1 == nth
        {
            actual ^= 1;
        }
        bump(&self.counters().progress, 1);
        match crate::expected(path.kernel, seed, self.arena.sweep_bits()) {
            Some(expected) if expected == actual => {
                bump(&self.counters().blocks, 1);
                ControlFlow::Continue(())
            }
            Some(expected) => {
                // the same block again: did the error repeat?
                let recheck = path.run(&mut self.arena, seed);
                self.send(Event::Fault(Fault {
                    cpu: self.slot.cpu,
                    kernel: path.kernel.name().into(),
                    path: path.name.into(),
                    seed,
                    burst: self.bursts,
                    block: position,
                    expected,
                    actual,
                    recheck,
                }));
                ControlFlow::Break(())
            }
            None => {
                let kernel = path.kernel.name();
                self.send(Event::Failed(format!(
                    "no embedded answer for seed {seed} of {kernel}"
                )));
                ControlFlow::Break(())
            }
        }
    }
}

/// SIGTERM and SIGINT become events: the run ends with its summary instead of dying.
fn watch_signals(events: Sender<Event>) -> Result<(), String> {
    let mut signals =
        Signals::new([SIGTERM, SIGINT]).map_err(|e| format!("cannot watch for signals: {e}"))?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for _ in signals.forever() {
                if events.send(Event::Signal).is_err() {
                    break;
                }
            }
        })
        .map(drop)
        .map_err(|e| format!("cannot start the signal thread: {e}"))
}

struct Reporter {
    shared: Arc<Shared>,
    /// The workers' threads, to wake them at the end.
    threads: Vec<Thread>,
    cpus: Vec<u32>,
    patterns: Vec<Pattern>,
    events: Receiver<Event>,
    origin: Instant,
    duration: Option<Duration>,
    heartbeat: Duration,
    stall_timeout: Duration,
    faults: u64,
    /// A record could not be written: nobody is reading.
    deaf: bool,
    /// Per CPU, its cpuidle residency when the workers began.
    idle_before: Vec<Vec<(String, u64)>>,
}

impl Reporter {
    fn say(&mut self, record: &Record) {
        self.deaf |= !emit(record);
    }

    fn per_cpu(&self, count: impl Fn(&Counters) -> &AtomicU64) -> Vec<(u32, u64)> {
        let counts = self.shared.workers.iter().map(|w| count(w).load(Relaxed));
        self.cpus.iter().copied().zip(counts).collect()
    }

    fn total(&self, count: impl Fn(&Counters) -> &AtomicU64) -> u64 {
        self.per_cpu(count).iter().map(|(_, n)| n).sum()
    }

    /// The first worker that made no progress for the stall timeout. `waiting` workers
    /// are calibrated and wait for the others: they are silent by design.
    fn stalled(
        &self,
        seen: &mut [(u64, Instant)],
        waiting: &[bool],
        now: Instant,
    ) -> Option<Record> {
        let workers = self.shared.workers.iter().zip(&self.cpus);
        for (((counters, cpu), (count, since)), waiting) in workers.zip(seen).zip(waiting) {
            let progress = counters.progress.load(Relaxed);
            if progress != *count || *waiting {
                (*count, *since) = (progress, now);
            } else if now.duration_since(*since) >= self.stall_timeout {
                return Some(Record::Stall {
                    cpu: *cpu,
                    silent_ms: millis(now.duration_since(*since)),
                });
            }
        }
        None
    }

    /// Print what happens until the run has a reason to end, then end it.
    fn watch(mut self) -> i32 {
        let workers = self.shared.workers.len();
        let mut ready = vec![false; workers];
        let mut seen = vec![(0, self.origin); workers];
        let mut seq = 0;
        let mut next_beat = self.origin + self.heartbeat;
        let deadline = self.duration.map(|duration| self.origin + duration);
        let reason = loop {
            let wake = deadline.map_or(next_beat, |deadline| deadline.min(next_beat));
            let wait = wake.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(wait) {
                Ok(Event::Ready(index)) => {
                    if let Some(flag) = ready.get_mut(index) {
                        *flag = true;
                    }
                    if ready.iter().all(|r| *r) {
                        self.idle_before =
                            self.cpus.iter().map(|c| cpus::idle_residency(*c)).collect();
                        self.shared.begin(Instant::now() + START_DELAY);
                        ready.fill(false);
                    }
                }
                Ok(Event::Slow(record)) => self.say(&record),
                Ok(Event::Fault(fault)) => {
                    self.faults += 1;
                    self.say(&Record::Fault(fault));
                    break Reason::Fault;
                }
                Ok(Event::Failed(message)) => {
                    self.say(&Record::Error { message });
                    break Reason::Error;
                }
                Ok(Event::Signal) => break Reason::Signal,
                Err(RecvTimeoutError::Disconnected) => {
                    let message = "every event source is gone".into();
                    self.say(&Record::Error { message });
                    break Reason::Error;
                }
                Err(RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if deadline.is_some_and(|deadline| now >= deadline) {
                        break Reason::Duration;
                    }
                    seq += 1;
                    next_beat += self.heartbeat;
                    let beat = Record::Heartbeat {
                        seq,
                        t_ms: millis(now.duration_since(self.origin)),
                        bursts: self.per_cpu(|w| &w.bursts),
                        blocks: self.total(|w| &w.blocks),
                        slow: self.total(|w| &w.slow),
                        skipped: self.total(|w| &w.skipped),
                    };
                    self.say(&beat);
                    if let Some(stall) = self.stalled(&mut seen, &ready, now) {
                        self.say(&stall);
                        break Reason::Stall;
                    }
                }
            }
            if self.deaf {
                break Reason::Error;
            }
        };
        self.finish(reason)
    }

    /// Stop the workers, report what they still had to say, and summarise. A run that
    /// would end clean ends as a stall instead when a worker does not answer the stop:
    /// the summary of a clean run says that every worker was alive to the end.
    fn finish(mut self, mut reason: Reason) -> i32 {
        self.shared.halt();
        self.threads.iter().for_each(Thread::unpark);
        let asked = Instant::now();
        let silent = loop {
            let done = |worker: &Counters| worker.done.load(Relaxed);
            let silent = self.shared.workers.iter().position(|w| !done(w));
            if silent.is_none() || asked.elapsed() >= STOP_PATIENCE {
                break silent;
            }
            thread::sleep(Duration::from_millis(1));
        };
        if let Some(cpu) = silent.and_then(|index| self.cpus.get(index).copied())
            && matches!(reason, Reason::Duration | Reason::Signal)
        {
            let silent_ms = millis(asked.elapsed());
            self.say(&Record::Stall { cpu, silent_ms });
            reason = Reason::Stall;
        }
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Fault(fault) => {
                    self.faults += 1;
                    self.say(&Record::Fault(fault));
                }
                Event::Failed(message) => {
                    self.say(&Record::Error { message });
                    reason = Reason::Error;
                }
                Event::Ready(_) | Event::Slow(_) | Event::Signal => {}
            }
        }
        if self.faults > 0 {
            reason = Reason::Fault;
        }
        if let Some(warmup) = self.shared.bench
            && matches!(reason, Reason::Duration | Reason::Signal)
            && let Some(record) = self.measured(warmup)
        {
            self.say(&record);
        }
        let shared = Arc::clone(&self.shared);
        let highest = |field: fn(&PatternTime) -> &AtomicU64, pattern: Pattern| {
            let workers = shared.workers.iter();
            let values = workers.map(|w| field(&w.patterns[pattern.index()]).load(Relaxed));
            values.max().unwrap_or(0)
        };
        let peak_of = |pattern: Pattern| highest(|t| &t.peak, pattern);
        let of_run = |field: fn(&PatternTime) -> &AtomicU64| {
            let patterns = self.patterns.iter();
            patterns.map(|p| highest(field, *p)).max().unwrap_or(0)
        };
        let line = top_line(of_run(|t| &t.sustained), of_run(|t| &t.peak));
        let first_top = first_top(line, shared.clock.width());
        let reached = |pattern: Pattern, after_deep: bool| -> u64 {
            let histograms = shared
                .workers
                .iter()
                .map(|w| w.histogram(pattern, after_deep));
            histograms.map(|buckets| reached(buckets, first_top)).sum()
        };
        for pattern in self.patterns.clone() {
            let of_workers = |field: fn(&PatternTime) -> &AtomicU64| {
                let times = shared.workers.iter();
                times.map(move |w| field(&w.patterns[pattern.index()]).load(Relaxed))
            };
            let sum = |field| of_workers(field).sum::<u64>();
            let record = Record::Pattern {
                name: pattern.name().into(),
                bursts: sum(|t| &t.bursts),
                skipped: sum(|t| &t.skipped),
                late_us: sum(|t| &t.late_ns) / 1000,
                late_max_us: of_workers(|t| &t.late_max_ns).max().unwrap_or(0) / 1000,
                burst_us: sum(|t| &t.burst_ns) / 1000,
                expected_us: sum(|t| &t.expected_ns) / 1000,
                spin_us: sum(|t| &t.spin_ns) / 1000,
                sleep_us: sum(|t| &t.sleep_ns) / 1000,
                clocked: sum(|t| &t.clocked),
                top: reached(pattern, false),
                deep_top: reached(pattern, true),
                peak: peak_of(pattern),
                probed: sum(|t| &t.probed),
                deep: sum(|t| &t.deep),
                probed_us: sum(|t| &t.probed_ns) / 1000,
                deep_us: sum(|t| &t.deep_us),
            };
            self.say(&record);
        }
        for (cpu, before) in self.cpus.clone().into_iter().zip(self.idle_before.clone()) {
            let states: Vec<(String, u64)> = cpus::idle_residency(cpu)
                .into_iter()
                .zip(&before)
                .filter(|((now, _), (then, _))| now == then)
                .map(|((name, now), (_, then))| (name, now.saturating_sub(*then)))
                .collect();
            if !states.is_empty() {
                self.say(&Record::Idle { cpu, states });
            }
        }
        let cpu_time = clock_gettime(ClockId::ProcessCPUTime);
        let end = Record::End {
            reason,
            t_ms: millis(self.origin.elapsed()),
            bursts: self.per_cpu(|w| &w.bursts),
            blocks: self.per_cpu(|w| &w.blocks),
            faults: self.faults,
            slow: self.total(|w| &w.slow),
            skipped: self.per_cpu(|w| &w.skipped),
            cpu_ms: u64::try_from(cpu_time.tv_sec).unwrap_or(0) * 1000
                + u64::try_from(cpu_time.tv_nsec).unwrap_or(0) / 1_000_000,
        };
        self.say(&end);
        reason.exit_code()
    }
}

impl Reporter {
    /// The `bench` record, once every worker has a measured window.
    fn measured(&self, warmup: Duration) -> Option<Record> {
        let (mut window_us, mut rate) = (Vec::new(), Vec::new());
        for (worker, cpu) in self.shared.workers.iter().zip(&self.cpus) {
            let ns = worker.window_ns.load(Relaxed);
            let blocks = u128::from(worker.window_blocks.load(Relaxed));
            let per_second = (blocks * 1_000_000_000).checked_div(u128::from(ns))?;
            window_us.push((*cpu, ns / 1000));
            rate.push((*cpu, u64::try_from(per_second).ok()?));
        }
        Some(Record::Bench {
            warmup_ms: millis(warmup),
            window_us,
            rate,
        })
    }
}

/// Start the workers and report until the run ends; `Err` when it cannot start.
fn execute(options: &Options) -> Result<i32, String> {
    let launched = Instant::now();
    // how far into its schedule the run begins (an origin ahead of the clock is now)
    let offset = options
        .origin
        .map(|at| Duration::from_nanos(monotonic_ns().saturating_sub(at)));
    let (sender, events) = mpsc::channel();
    watch_signals(sender.clone())?;
    let allowed = cpus::allowed().map_err(|e| format!("cannot read the affinity mask: {e}"))?;
    let chosen = match &options.cpus {
        Some(wanted) => {
            if let Some(outside) = wanted.iter().find(|cpu| !allowed.contains(cpu)) {
                return Err(format!("CPU {outside} is not in the affinity mask"));
            }
            wanted.clone()
        }
        None => allowed,
    };
    if chosen.is_empty() || options.patterns.is_empty() {
        return Err("no CPU or no pattern to run".into());
    }
    if let Some(expected) = options.expect_cpus.filter(|n| *n != chosen.len()) {
        return Err(format!(
            "the run would cover {} CPUs, the caller expects {expected}",
            chosen.len()
        ));
    }
    // benchmark mode follows no schedule
    let patterns: &[Pattern] = if options.bench {
        &[]
    } else {
        &options.patterns
    };
    let mut paths = kernels::paths();
    // The benchmark keeps the mix it always had: its rates compare with earlier ones.
    // The sweep's table is built here, once for all workers, and only for a schedule.
    let size = (!options.bench).then(|| sweep_size(&chosen));
    let sweep = match size.and_then(|size| size.chosen) {
        Some(bits) => {
            let mib = sweep_bytes(bits) >> 20;
            let table = SweepTable::new(bits)
                .map_err(|e| format!("cannot allocate the {mib} MiB sweep table: {e}"))?;
            Some(Arc::new(table))
        }
        None => None,
    };
    if sweep.is_none() {
        paths.retain(|path| path.kernel != Kernel::Sweep);
    }
    let clock = if chosen.iter().all(|cpu| Aperf::open(*cpu).is_some()) {
        Clock::Aperf
    } else {
        Clock::Rate
    };
    let deepest: Option<Vec<String>> = chosen
        .iter()
        .map(|cpu| DeepIdle::open(*cpu).map(|probe| probe.name))
        .collect();
    let deepest = deepest.and_then(|names| names.into_iter().next());
    let mut isa: Vec<String> = Vec::new();
    for name in paths.iter().flat_map(|path| path.isa) {
        if !isa.iter().any(|known| known == name) {
            isa.push((*name).to_owned());
        }
    }
    let start = Record::Start {
        version: env!("CARGO_PKG_VERSION").into(),
        seed: options.seed,
        cpus: chosen.clone(),
        isa,
        paths: paths.iter().map(Path::label).collect(),
        patterns: patterns.iter().map(|p| p.name().into()).collect(),
        duration_ms: options.duration.map_or(0, millis),
        heartbeat_ms: millis(options.heartbeat),
        offset_ms: offset.filter(|_| !options.bench).map_or(0, millis),
        clock: clock.name().into(),
        deepest: deepest.clone().unwrap_or_else(|| "none".into()),
        sweep_mib: sweep
            .as_ref()
            .map_or(0, |table| sweep_bytes(table.bits()) >> 20),
        sweep_wanted_mib: size.map_or(0, |size| sweep_bytes(size.wanted) >> 20),
    };
    // The workers sleep, the process exits under them: they are never joined.
    let shared = Arc::new(Shared {
        schedule: Schedule::new(options.seed, patterns),
        origin: offset.and_then(|offset| launched.checked_sub(offset)),
        bench: options.bench.then_some(options.warmup),
        paths,
        sweep,
        clock,
        deep_idle: deepest.is_some(),
        stop: AtomicBool::new(false),
        start: Mutex::new(None),
        started: Condvar::new(),
        inject_fault: options.inject_fault,
        injectable_blocks: AtomicU64::new(0),
        inject_stall: options.inject_stall,
        stallable_bursts: AtomicU64::new(0),
        workers: chosen.iter().map(|_| Counters::new()).collect(),
    });
    let deaf = !emit(&start);
    let mut threads = Vec::with_capacity(chosen.len());
    for (index, slot) in cpus::slots(&chosen).into_iter().enumerate() {
        let (shared, events) = (Arc::clone(&shared), sender.clone());
        let worker = thread::Builder::new()
            .name(format!("cpu{}", slot.cpu))
            .spawn(move || work(shared, index, slot, events))
            .map_err(|e| format!("cannot start the worker for CPU {}: {e}", slot.cpu))?;
        threads.push(worker.thread().clone());
    }
    let reporter = Reporter {
        shared,
        threads,
        cpus: chosen,
        patterns: patterns.to_vec(),
        events,
        origin: launched,
        duration: options.duration,
        heartbeat: options.heartbeat,
        stall_timeout: options.stall_timeout,
        faults: 0,
        deaf,
        idle_before: Vec::new(),
    };
    Ok(reporter.watch())
}

/// Every block of every path this CPU has, once, against the embedded answers; the sweep
/// with the table a run on these CPUs would use.
fn self_test() -> i32 {
    let chosen = sweep_size(&cpus::allowed().unwrap_or_default()).chosen;
    let table = chosen.and_then(|bits| SweepTable::new(bits).ok());
    match &table {
        Some(table) => println!("sweep table: {} MiB", sweep_bytes(table.bits()) >> 20),
        None => println!("sweep: no memory to spare for its table, not tested"),
    }
    let bits = table.as_ref().map_or(0, |table| table.bits());
    let with_sweep = table.is_some();
    let mut arena = Arena::new(table.map(Arc::new));
    let mut code = EXIT_CLEAN;
    let paths = kernels::paths().into_iter();
    for path in paths.filter(|path| with_sweep || path.kernel != Kernel::Sweep) {
        let started = Instant::now();
        let wrong = (0..SEEDS)
            .filter(|seed| {
                crate::expected(path.kernel, *seed, bits) != Some(path.run(&mut arena, *seed))
            })
            .count();
        let per_block = started.elapsed() / SEEDS;
        if wrong == 0 {
            println!(
                "{}: {SEEDS} blocks match, {per_block:.1?} each",
                path.label()
            );
        } else {
            println!("{}: {wrong} of {SEEDS} blocks WRONG", path.label());
            code = EXIT_FAULT;
        }
    }
    code
}

/// The whole program after its command line; the return value is the exit code.
pub fn run(options: &Options) -> i32 {
    if options.self_test {
        return self_test();
    }
    execute(options).unwrap_or_else(|why| fail(&why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of `clocks` count as the top clock against a run's `sustained` and
    /// `steady` peaks, through the histogram as a run's summary counts them.
    fn at_top(sustained: u64, steady: u64, clocks: &[u64]) -> u64 {
        let width = Clock::Aperf.width();
        let histogram: Vec<AtomicU32> = (0..CLOCK_BUCKETS).map(|_| AtomicU32::new(0)).collect();
        for clock in clocks {
            histogram[bucket(*clock, width)].fetch_add(1, Relaxed);
        }
        reached(&histogram, first_top(top_line(sustained, steady), width))
    }

    #[test]
    fn top_clock_ignores_short_window_noise() {
        // a 7700X boosting to 5750 MHz: its 100 us windows read up to 5937 MHz, its
        // 1 ms windows 5752; the wakes reach 5751
        let wakes = [5751, 5750, 5748, 5751];
        assert_eq!(at_top(5752, 5937, &wakes), 4);
        // wakes held far below the boost limit still fail
        assert_eq!(at_top(5752, 5937, &[4000, 4100, 3900]), 0);
        // without a 1 ms window the 100 us peak is the reference
        assert_eq!(at_top(0, 5750, &wakes), 4);
        assert_eq!(at_top(0, 5750, &[4000]), 0);
    }
}
