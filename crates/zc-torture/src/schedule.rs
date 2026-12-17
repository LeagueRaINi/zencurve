//! The load shape: a schedule of bursts and idles that is a pure function of the seed.
//!
//! Time is cut into phases of 1.5 to 3.5 s. A phase has one pattern and decides how the
//! workers relate to each other; inside it every worker follows a list of steps, each an
//! idle followed by a burst, placed on the phase's own clock. Bursts end by the clock, not
//! by a count of work: a core that runs slow (it just woke at the bottom of its frequency
//! ramp) does fewer blocks, and the shape stays what the schedule says.
//!
//! The same seed gives the same phases and the same steps on every machine. What the
//! steps select from (which kernels and instruction sets exist) belongs to the machine.

use std::collections::VecDeque;
use std::time::Duration;

use crate::cpus::Slot;
use crate::spec::Stream;

const US: u64 = 1_000;
const MS: u64 = 1_000_000;

/// What a random stream of the schedule decides.
const PHASES: u64 = 1;
const TIMELINE: u64 = 2;
const CHOICE: u64 = 3;

/// A gap shorter than this is spent spinning on `pause` (the core stays in C0 at its
/// clock, only the load drops); a longer one sleeps, and the core picks an idle state.
pub const SPIN_BELOW: Duration = Duration::from_micros(60);

/// What a phase does with its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pattern {
    /// Mostly idle, sharp single bursts: the load of an operating system booting.
    ///
    /// Sleeps of 15 to 400 ms let the core reach its deepest idle state and the governor
    /// drop clock and voltage; then 30 us to 4 ms of work arrive at once, sometimes with a
    /// second burst a moment later. Every burst starts at the bottom of the frequency ramp
    /// and runs through the wake-up and the first boost steps: the lightly loaded,
    /// highest-frequency, changing-voltage corner where an offset that survives hours of
    /// sustained load fails.
    Boot,
    /// Rapid on/off: trains of 4 to 48 equal bursts (20 to 600 us) with equal gaps (3 us
    /// to 2.5 ms), a new rhythm for each train.
    ///
    /// Each edge is a load step on the core's supply; a train repeats that step at one
    /// frequency between roughly 300 Hz and 40 kHz, so the trains sweep the band where the
    /// regulator and the supply network answer with droop and overshoot. The short gaps
    /// spin (current steps at a constant clock), the long ones enter and leave shallow
    /// idle states.
    Chatter,
    /// Ramps: bursts growing from tens of microseconds to tens of milliseconds while the
    /// duty cycle climbs from 10 to 90 %, then back down, each ramp starting from a deep
    /// idle.
    ///
    /// The frequency governor and the boost controller follow the rising and falling
    /// utilisation, so the work is done at the operating points between idle and full
    /// boost, one after another in both directions: the middle of the voltage/frequency
    /// curve, which a sustained load passes through once and never tests.
    Ramp,
    /// A lone thread wakes to its top clock: sleeps of 0.5 to 200 ms, then one burst of
    /// 20 us to 5 ms (sometimes a second one a moment later), by one thread of the core
    /// at a time while the other sleeps on.
    ///
    /// The sleeps are long enough for the core to power-gate (CC6) and, with the other
    /// cores asleep too, for the package to follow. The burst finds one core awake,
    /// alone on the shared supply and cool, and the boost controller free to give it the
    /// highest clock the CPU has: the moment a preferred core lives through hundreds of
    /// times a second on a desktop, and that a sustained load never produces. The bursts
    /// draw scalar integer and SSE/AVX2 floating-point work and the memory sweep, often
    /// interleaved block by block, so the core also stalls on L3 and RAM and resumes at
    /// full clock.
    Wake,
}

impl Pattern {
    pub const ALL: [Self; 4] = [Self::Boot, Self::Chatter, Self::Ramp, Self::Wake];

    pub fn name(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Chatter => "chatter",
            Self::Ramp => "ramp",
            Self::Wake => "wake",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// How the two SMT siblings of a core relate during a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Smt {
    /// In phase: both wake and burst at the same instants, so the core goes from idle to
    /// two loaded threads in one step.
    Together,
    /// Out of phase: the second sibling bursts when the first one stops, so the core
    /// stays awake while the load moves from one thread to the other.
    Alternate,
    /// Each sibling follows its own steps: every overlap happens sooner or later.
    Free,
    /// One timeline for the core, each of its bursts given to one sibling: the core never
    /// has two threads awake.
    Alone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub index: u64,
    pub pattern: Pattern,
    /// From the start of the run.
    pub start: Duration,
    pub len: Duration,
    pub smt: Smt,
    /// All cores share one list of steps (the whole package steps at once) instead of
    /// each following its own.
    pub cores_together: bool,
}

/// One idle followed by one burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// When the burst starts, from the start of the phase.
    pub at: Duration,
    pub burst: Duration,
    /// Random bits for the worker's choice of kernel, instruction set and first seed.
    pub pick: u64,
}

#[derive(Debug, Clone)]
pub struct Schedule {
    seed: u64,
    patterns: Vec<Pattern>,
}

impl Schedule {
    pub fn new(seed: u64, patterns: &[Pattern]) -> Self {
        Self {
            seed,
            patterns: patterns.to_vec(),
        }
    }

    /// The phases, without end. The patterns take turns in shuffled rounds: no pattern
    /// runs more than twice in a row, and the two mostly idle ones (boot, wake) fill at
    /// most four phases in a row, 14 s (the runner calls a lane without CPU time for 30 s
    /// a stall).
    pub fn phases(&self) -> Phases<'_> {
        Phases {
            patterns: &self.patterns,
            stream: Stream::keyed(self.seed, &[PHASES]),
            round: Vec::new(),
            index: 0,
            start: 0,
        }
    }

    /// The steps of the worker in `slot` during `phase`.
    pub fn steps(&self, phase: &Phase, slot: Slot) -> Steps {
        let core = if phase.cores_together {
            0
        } else {
            1 + u64::from(slot.core)
        };
        let sibling = match phase.smt {
            Smt::Together | Smt::Alternate | Smt::Alone => 0,
            Smt::Free => 1 + u64::from(slot.sibling),
        };
        Steps {
            pattern: phase.pattern,
            len: nanos(phase.len),
            alternate: phase.smt == Smt::Alternate,
            second: slot.sibling % 2 == 1,
            turns: (phase.smt == Smt::Alone).then_some((slot.sibling, slot.siblings.max(1))),
            timeline: Stream::keyed(self.seed, &[TIMELINE, phase.index, core, sibling]),
            choice: Stream::keyed(self.seed, &[CHOICE, phase.index, u64::from(slot.cpu)]),
            cursor: 0,
            figure: VecDeque::new(),
        }
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone)]
pub struct Phases<'a> {
    patterns: &'a [Pattern],
    stream: Stream,
    /// The patterns still to come in this round.
    round: Vec<Pattern>,
    index: u64,
    start: u64,
}

impl Iterator for Phases<'_> {
    type Item = Phase;

    fn next(&mut self) -> Option<Phase> {
        if self.round.is_empty() {
            self.round = self.patterns.to_vec();
            for last in (1..self.round.len()).rev() {
                let other = self.stream.below(last as u64 + 1) as usize;
                self.round.swap(last, other);
            }
        }
        let pattern = self.round.pop()?;
        let len = 1500 * MS + self.stream.below(2000 * MS);
        let smt = match self.stream.below(8) {
            0..=2 => Smt::Together,
            3..=5 => Smt::Alternate,
            _ => Smt::Free,
        };
        let cores_together = self.stream.below(2) == 0;
        // a lone wake is one thread of one core: never a sibling, never the package with it
        let lone = pattern == Pattern::Wake;
        let phase = Phase {
            index: self.index,
            pattern,
            start: Duration::from_nanos(self.start),
            len: Duration::from_nanos(len),
            smt: if lone { Smt::Alone } else { smt },
            cores_together: cores_together && !lone,
        };
        self.index += 1;
        self.start += len;
        Some(phase)
    }
}

/// The steps of one worker in one phase; ends when the next one would not fit.
#[derive(Debug, Clone)]
pub struct Steps {
    pattern: Pattern,
    len: u64,
    alternate: bool,
    second: bool,
    /// [`Smt::Alone`]: this worker's rank among its core's siblings, and their number.
    turns: Option<(u32, u32)>,
    /// Shared by the workers that move together in this phase.
    timeline: Stream,
    /// This worker's own.
    choice: Stream,
    cursor: u64,
    /// The (gap, burst, sibling) of the figure being played: one wake, one train, one
    /// ramp. The sibling is the one the burst is for, when it is for one only.
    figure: VecDeque<(u64, u64, Option<u32>)>,
}

impl Steps {
    fn draw(&mut self) {
        let t = &mut self.timeline;
        match self.pattern {
            Pattern::Boot => {
                let deep = t.log_uniform(15 * MS, 400 * MS);
                self.figure
                    .push_back((deep, t.log_uniform(30 * US, 4 * MS), None));
                // an interrupt and the work it queued: a second burst before the core is deep again
                if t.below(6) == 0 {
                    let short = t.log_uniform(80 * US, 1500 * US);
                    self.figure
                        .push_back((short, t.log_uniform(30 * US, MS), None));
                }
            }
            Pattern::Chatter => {
                let breath = t.log_uniform(MS, 12 * MS);
                let burst = t.log_uniform(20 * US, 600 * US);
                let gap = t.log_uniform(3 * US, 2500 * US);
                let count = 4 + t.below(45);
                self.figure.push_back((breath, burst, None));
                self.figure.extend((1..count).map(|_| (gap, burst, None)));
            }
            Pattern::Wake => {
                let siblings = self.turns.map_or(1, |(_, siblings)| siblings);
                let who = Some(t.below(u64::from(siblings)) as u32);
                let sleep = t.log_uniform(500 * US, 200 * MS);
                self.figure
                    .push_back((sleep, t.log_uniform(20 * US, 5 * MS), who));
                // the work the wake queued, a moment later on the same thread
                if t.below(6) == 0 {
                    let gap = t.log_uniform(50 * US, 500 * US);
                    self.figure
                        .push_back((gap, t.log_uniform(20 * US, MS), who));
                }
            }
            Pattern::Ramp => {
                let rest = t.log_uniform(20 * MS, 150 * MS);
                let low = t.log_uniform(20 * US, 80 * US) as f64;
                let high = t.log_uniform(4 * MS, 40 * MS) as f64;
                let rungs = 8 + t.below(9);
                let rung = |i: u64| {
                    let height = i as f64 / (rungs - 1) as f64;
                    let burst = low * (high / low).powf(height);
                    let duty = 0.1 + 0.8 * height;
                    let gap = (burst * (1.0 - duty) / duty).clamp(60e3, 30e6);
                    (gap as u64, burst as u64, None)
                };
                let up_and_down = (0..rungs).chain((0..rungs - 1).rev());
                self.figure.extend(up_and_down.map(rung));
                if let Some(first) = self.figure.front_mut() {
                    first.0 = rest;
                }
            }
        }
    }
}

impl Iterator for Steps {
    type Item = Step;

    fn next(&mut self) -> Option<Step> {
        loop {
            if self.figure.is_empty() {
                self.draw();
            }
            let (gap, burst, who) = self.figure.pop_front()?;
            // out of phase, a slot holds both siblings' bursts back to back
            let (lead, slot) = match (self.alternate, self.second) {
                (false, _) => (0, burst),
                (true, false) => (0, 2 * burst),
                (true, true) => (burst, 2 * burst),
            };
            let end = self.cursor + gap + slot;
            if end > self.len {
                self.len = 0;
                return None;
            }
            let at = self.cursor + gap + lead;
            self.cursor = end;
            // a burst for a sibling: this worker sleeps through it
            if who.is_some_and(|who| self.turns.is_some_and(|(mine, _)| mine != who)) {
                continue;
            }
            return Some(Step {
                at: Duration::from_nanos(at),
                burst: Duration::from_nanos(burst),
                pick: self.choice.word(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(cpu: u32, core: u32, sibling: u32, siblings: u32) -> Slot {
        Slot {
            cpu,
            core,
            sibling,
            siblings,
        }
    }

    /// The first phases of `seed` with the steps of two SMT siblings and a second core.
    fn unroll(seed: u64) -> Vec<(Phase, [Vec<Step>; 3])> {
        let schedule = Schedule::new(seed, &Pattern::ALL);
        schedule
            .phases()
            .take(12)
            .map(|phase| {
                let steps = [slot(0, 0, 0, 2), slot(1, 0, 1, 2), slot(2, 2, 0, 2)]
                    .map(|slot| schedule.steps(&phase, slot).collect());
                (phase, steps)
            })
            .collect()
    }

    #[test]
    fn a_schedule_is_reproducible_from_its_seed_and_keeps_its_shape() {
        let run = unroll(7);
        assert_eq!(run, unroll(7), "the same seed must give the same schedule");
        assert_ne!(run, unroll(8), "another seed must give another schedule");

        let mut next_start = Duration::ZERO;
        for (phase, [first, second, other_core]) in &run {
            assert_eq!(phase.start, next_start, "phases are contiguous");
            next_start += phase.len;
            for steps in [first, second, other_core] {
                assert!(!steps.is_empty(), "phase {} has no steps", phase.index);
                let mut free_from = Duration::ZERO;
                for step in steps {
                    assert!(step.at >= free_from, "bursts overlap in {phase:?}");
                    let idle = step.at - free_from;
                    free_from = step.at + step.burst;
                    let micros = step.burst.as_micros();
                    assert!((20..=40_000).contains(&micros), "burst of {micros} us");
                    if phase.pattern == Pattern::Wake {
                        assert!(micros <= 5000, "a wake burst of {micros} us");
                        // a long sleep, or the short gap before the work the wake queued
                        assert!(idle.as_micros() >= 50, "{idle:?} before a wake burst");
                    }
                }
                assert!(free_from <= phase.len, "a burst leaves {phase:?}");
            }
            // what the phase promises about the siblings of one core
            let starts = |steps: &[Step]| steps.iter().map(|s| s.at).collect::<Vec<_>>();
            match phase.smt {
                Smt::Together => assert_eq!(starts(first), starts(second)),
                Smt::Alternate => {
                    let handed_over: Vec<_> = first.iter().map(|s| s.at + s.burst).collect();
                    assert_eq!(handed_over, starts(second));
                }
                Smt::Free => assert_ne!(starts(first), starts(second)),
                Smt::Alone => {
                    // the siblings take turns: never two threads of the core awake
                    let awake = |s: &Step| s.at..s.at + s.burst;
                    for mine in first {
                        let overlap = second.iter().find(|theirs| {
                            awake(mine).start < awake(theirs).end
                                && awake(theirs).start < awake(mine).end
                        });
                        assert!(overlap.is_none(), "{mine:?} and {overlap:?} in {phase:?}");
                    }
                    assert_eq!(phase.pattern, Pattern::Wake);
                }
            }
            assert_eq!(
                starts(first) == starts(other_core),
                phase.cores_together,
                "cores in {phase:?}"
            );
        }
        // every pattern in every round
        for round in run.as_chunks::<4>().0 {
            for pattern in Pattern::ALL {
                assert!(round.iter().any(|(phase, _)| phase.pattern == pattern));
            }
        }
    }
}
