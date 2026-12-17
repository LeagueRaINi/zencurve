//! What `zc-torture` says and how it ends, for whoever judges a run (the `zencurve`
//! backend of zc-stress).
//!
//! One record per line on stdout, each written with a single `write`: what is in the pipe
//! survives the death of the process. A line is `zct <kind> key=value ...`; values hold no
//! spaces, except the message of an `error` record, which runs to the end of the line.
//!
//! ```text
//! zct start proto=3 version=0.1.0 seed=42 cpus=0,1 isa=sse2,avx2 paths=muldiv/scalar,fma/avx2 patterns=boot,chatter,ramp,wake duration_ms=0 heartbeat_ms=1000 offset_ms=0 clock=aperf deepest=C3 sweep_mib=64 sweep_wanted_mib=64
//! zct hb seq=1 t_ms=1000 bursts=0:152,1:149 blocks=16124 slow=0 skipped=0
//! zct slow cpu=1 kernel=aes path=vaes512 blocks=4 expected_us=21 actual_us=30211
//! zct fault cpu=1 kernel=aes path=vaes512 seed=17 burst=1523 block=3 expected=0123456789abcdef actual=0123456789abcdee recheck=0123456789abcdef
//! zct stall cpu=1 silent_ms=10004
//! zct error msg=cannot pin a worker to CPU 5: Invalid argument
//! zct pattern name=wake bursts=30 skipped=0 late_us=5400 late_max_us=410 burst_us=1200 expected_us=1100 spin_us=0 sleep_us=4000000 clocked=30 top=21 deep_top=17 peak=5712 probed=28 deep=24 probed_us=3900000 deep_us=3610000
//! zct bench warmup_ms=3000 window_us=0:16999912,1:16999873 rate=0:268113,1:267911
//! zct idle cpu=1 POLL=12 C1=40211 C2=181440 C3=3529120
//! zct end reason=signal t_ms=4012 bursts=0:1523,1:1498 blocks=0:9000,1:8900 faults=0 slow=3 skipped=0:1,1:0 cpu_ms=1234
//! ```

use std::fmt;
use std::str::FromStr;

/// First word of every line.
pub const TAG: &str = "zct";
/// Version of this protocol, in the `start` record. Fields added since (the clock, idle
/// and sweep-table fields of `start`, the clock and idle evidence of `pattern`) are read
/// as empty or 0 when a line lacks them, and a reader ignores fields it does not know:
/// the version changes only when a field's meaning does.
pub const PROTO: u32 = 3;

/// The requested duration was reached and no block was wrong.
pub const EXIT_CLEAN: i32 = 0;
/// Stopped by SIGTERM or SIGINT before the duration (or without one); no block was wrong
/// up to then.
pub const EXIT_STOPPED: i32 = 10;
/// A block gave a wrong result: a `fault` record says which.
pub const EXIT_FAULT: i32 = 11;
/// A worker stopped making progress: a `stall` record says which.
pub const EXIT_STALL: i32 = 12;
/// The run could not be carried out (bad arguments, a CPU that cannot be pinned, a
/// missing answer): an `error` record says why. Nothing was judged.
pub const EXIT_INTERNAL: i32 = 13;

/// Why a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Duration,
    Signal,
    Fault,
    Stall,
    Error,
}

impl Reason {
    const ALL: [Self; 5] = [
        Self::Duration,
        Self::Signal,
        Self::Fault,
        Self::Stall,
        Self::Error,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Duration => "duration",
            Self::Signal => "signal",
            Self::Fault => "fault",
            Self::Stall => "stall",
            Self::Error => "error",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            Self::Duration => EXIT_CLEAN,
            Self::Signal => EXIT_STOPPED,
            Self::Fault => EXIT_FAULT,
            Self::Stall => EXIT_STALL,
            Self::Error => EXIT_INTERNAL,
        }
    }
}

/// A block whose result differed from its embedded answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub cpu: u32,
    pub kernel: String,
    pub path: String,
    /// The block's seed: its index in the kernel's answers.
    pub seed: u32,
    /// The worker's burst the block ran in, from 1; 0 is the calibration at startup.
    pub burst: u64,
    /// The block's position in that burst, from 0.
    pub block: u64,
    pub expected: u64,
    pub actual: u64,
    /// The same block computed again right after: equal to `expected` when the error did
    /// not repeat.
    pub recheck: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Start {
        version: String,
        /// The schedule seed: the same seed replays the same schedule.
        seed: u64,
        cpus: Vec<u32>,
        /// Instruction sets beyond the x86-64 baseline that the paths in use execute.
        isa: Vec<String>,
        /// `kernel/path` of every path in use.
        paths: Vec<String>,
        patterns: Vec<String>,
        /// 0: until stopped.
        duration_ms: u64,
        heartbeat_ms: u64,
        /// How far into its schedule the run began: 0, or with `--origin` the age of the
        /// origin when the process started.
        offset_ms: u64,
        /// How the clock of a burst is measured: `aperf` (the cycles the core ran, `peak`
        /// in MHz) or `rate` (work per time against the fastest the path ran, `peak` in
        /// per mille); empty from a version that did not measure it.
        clock: String,
        /// The deepest idle state the CPUs may enter (`none` without a cpuidle driver);
        /// empty from a version that did not look.
        deepest: String,
        /// The memory sweep's table: its size, and the size it should have (twice the
        /// L3). Smaller when the memory available was short; 0 without the sweep (the
        /// benchmark, or no memory to spare at all).
        sweep_mib: u64,
        sweep_wanted_mib: u64,
    },
    /// Once per heartbeat interval; all counts are since the start.
    Heartbeat {
        seq: u64,
        t_ms: u64,
        /// Bursts completed per CPU (`--bench`: rounds of the mix).
        bursts: Vec<(u32, u64)>,
        /// Blocks verified, all CPUs.
        blocks: u64,
        /// Bursts that took far longer than their calibrated time.
        slow: u64,
        /// Steps dropped because their slot had passed.
        skipped: u64,
    },
    /// A burst that took far longer than the calibrated time of its blocks: the core was
    /// not running the code (clock stretch, preemption, an SMI). Not a fault.
    Slow {
        cpu: u32,
        kernel: String,
        path: String,
        blocks: u64,
        expected_us: u64,
        actual_us: u64,
    },
    Fault(Fault),
    Stall {
        cpu: u32,
        silent_ms: u64,
    },
    Error {
        message: String,
    },
    /// Where the workers' time went while this pattern ran, summed over the CPUs.
    Pattern {
        name: String,
        bursts: u64,
        /// Steps of this pattern dropped because their slot had passed.
        skipped: u64,
        /// How long after their time the bursts began, summed, and the latest of them.
        /// After a long idle this is how long the core took to wake.
        late_us: u64,
        late_max_us: u64,
        burst_us: u64,
        /// The calibrated time of the blocks those bursts ran.
        expected_us: u64,
        spin_us: u64,
        sleep_us: u64,
        /// Bursts whose clock was measured, how many of them reached 97 % of the run's
        /// top clock (the highest clock any burst of the run, all patterns and CPUs, held
        /// over 1 ms with APERF; over a whole measuring window when none ran that long),
        /// and how many of those came right after a sleep in the deepest idle state.
        clocked: u64,
        top: u64,
        deep_top: u64,
        /// The highest clock a burst of this pattern held over a whole measuring window
        /// (100 us with APERF, a block by rate), in the unit of `start`'s `clock`.
        peak: u64,
        /// Sleeps before a burst over which the deepest idle state was watched, how many
        /// of them entered it, how long they lasted and how much of that was spent in it.
        probed: u64,
        deep: u64,
        probed_us: u64,
        deep_us: u64,
    },
    /// The measurement of a `--bench` run, just before `end`. Printed only when the run
    /// ended clean (at its duration or by a signal) and every CPU got past the warm-up.
    Bench {
        /// Excluded from the measurement, from the common start of the workers.
        warmup_ms: u64,
        /// Per CPU, the measured window: from the first round that ended after the
        /// warm-up to the last round that ended before the stop.
        window_us: Vec<(u32, u64)>,
        /// Per CPU, verified blocks per second over its window.
        rate: Vec<(u32, u64)>,
    },
    /// Per CPU, just before `end`: how long it spent in each of its cpuidle states while
    /// the workers ran (microseconds, by the kernel's account). Absent where the kernel
    /// has no cpuidle driver (a virtual machine). A run whose CPUs never reached their
    /// deepest state did not test waking from it.
    Idle {
        cpu: u32,
        /// State name (as in `cpuidle/stateN/name`, characters other than letters,
        /// digits and `_` replaced by `_`) and residency.
        states: Vec<(String, u64)>,
    },
    /// Always the last line of a run that was not killed.
    End {
        reason: Reason,
        t_ms: u64,
        bursts: Vec<(u32, u64)>,
        /// Blocks verified per CPU.
        blocks: Vec<(u32, u64)>,
        faults: u64,
        slow: u64,
        /// Steps dropped per CPU because their slot had passed.
        skipped: Vec<(u32, u64)>,
        /// CPU time of the whole process, from the kernel's clock.
        cpu_ms: u64,
    },
}

fn list<T: fmt::Display>(items: &[T]) -> String {
    let items: Vec<String> = items.iter().map(T::to_string).collect();
    items.join(",")
}

fn per_cpu(counts: &[(u32, u64)]) -> String {
    let items: Vec<String> = counts.iter().map(|(c, n)| format!("{c}:{n}")).collect();
    items.join(",")
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{TAG} ")?;
        match self {
            Self::Start {
                version,
                seed,
                cpus,
                isa,
                paths,
                patterns,
                duration_ms,
                heartbeat_ms,
                offset_ms,
                clock,
                deepest,
                sweep_mib,
                sweep_wanted_mib,
            } => write!(
                f,
                "start proto={PROTO} version={version} seed={seed} cpus={} isa={} paths={} \
                 patterns={} duration_ms={duration_ms} heartbeat_ms={heartbeat_ms} \
                 offset_ms={offset_ms} clock={clock} deepest={deepest} \
                 sweep_mib={sweep_mib} sweep_wanted_mib={sweep_wanted_mib}",
                list(cpus),
                list(isa),
                list(paths),
                list(patterns),
            ),
            Self::Heartbeat {
                seq,
                t_ms,
                bursts,
                blocks,
                slow,
                skipped,
            } => write!(
                f,
                "hb seq={seq} t_ms={t_ms} bursts={} blocks={blocks} slow={slow} skipped={skipped}",
                per_cpu(bursts),
            ),
            Self::Slow {
                cpu,
                kernel,
                path,
                blocks,
                expected_us,
                actual_us,
            } => write!(
                f,
                "slow cpu={cpu} kernel={kernel} path={path} blocks={blocks} \
                 expected_us={expected_us} actual_us={actual_us}"
            ),
            Self::Fault(fault) => {
                let Fault {
                    cpu,
                    kernel,
                    path,
                    seed,
                    burst,
                    block,
                    expected,
                    actual,
                    recheck,
                } = fault;
                write!(
                    f,
                    "fault cpu={cpu} kernel={kernel} path={path} seed={seed} burst={burst} \
                     block={block} expected={expected:016x} actual={actual:016x} \
                     recheck={recheck:016x}"
                )
            }
            Self::Stall { cpu, silent_ms } => write!(f, "stall cpu={cpu} silent_ms={silent_ms}"),
            Self::Error { message } => {
                write!(f, "error msg={}", message.replace(['\n', '\r'], " "))
            }
            Self::Pattern {
                name,
                bursts,
                skipped,
                late_us,
                late_max_us,
                burst_us,
                expected_us,
                spin_us,
                sleep_us,
                clocked,
                top,
                deep_top,
                peak,
                probed,
                deep,
                probed_us,
                deep_us,
            } => write!(
                f,
                "pattern name={name} bursts={bursts} skipped={skipped} late_us={late_us} \
                 late_max_us={late_max_us} burst_us={burst_us} expected_us={expected_us} \
                 spin_us={spin_us} sleep_us={sleep_us} clocked={clocked} top={top} \
                 deep_top={deep_top} peak={peak} probed={probed} deep={deep} \
                 probed_us={probed_us} deep_us={deep_us}"
            ),
            Self::Bench {
                warmup_ms,
                window_us,
                rate,
            } => write!(
                f,
                "bench warmup_ms={warmup_ms} window_us={} rate={}",
                per_cpu(window_us),
                per_cpu(rate),
            ),
            Self::Idle { cpu, states } => {
                write!(f, "idle cpu={cpu}")?;
                states
                    .iter()
                    .try_for_each(|(name, us)| write!(f, " {name}={us}"))
            }
            Self::End {
                reason,
                t_ms,
                bursts,
                blocks,
                faults,
                slow,
                skipped,
                cpu_ms,
            } => write!(
                f,
                "end reason={} t_ms={t_ms} bursts={} blocks={} faults={faults} slow={slow} \
                 skipped={} cpu_ms={cpu_ms}",
                reason.name(),
                per_cpu(bursts),
                per_cpu(blocks),
                per_cpu(skipped),
            ),
        }
    }
}

/// The `key=value` fields of one line.
struct Fields<'a>(Vec<(&'a str, &'a str)>);

impl<'a> Fields<'a> {
    fn text(&self, key: &str) -> Result<&'a str, String> {
        self.0
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| *value)
            .ok_or_else(|| format!("no {key}"))
    }

    fn number<T: FromStr>(&self, key: &str) -> Result<T, String> {
        let text = self.text(key)?;
        text.parse().map_err(|_| format!("{key}={text}"))
    }

    /// A field added after its record: absent is 0, present must be a number.
    fn later_number(&self, key: &str) -> Result<u64, String> {
        match self.text(key) {
            Ok(_) => self.number(key),
            Err(_) => Ok(0),
        }
    }

    /// A field added after its record: absent is empty.
    fn later_text(&self, key: &str) -> String {
        self.text(key).unwrap_or_default().to_owned()
    }

    fn hex(&self, key: &str) -> Result<u64, String> {
        let text = self.text(key)?;
        u64::from_str_radix(text, 16).map_err(|_| format!("{key}={text}"))
    }

    fn list<T: FromStr>(&self, key: &str) -> Result<Vec<T>, String> {
        let text = self.text(key)?;
        text.split(',')
            .filter(|item| !item.is_empty())
            .map(|item| item.parse().map_err(|_| format!("{key}={text}")))
            .collect()
    }

    fn per_cpu(&self, key: &str) -> Result<Vec<(u32, u64)>, String> {
        let text = self.text(key)?;
        let pair = |item: &str| {
            let (cpu, count) = item.split_once(':')?;
            Some((cpu.parse().ok()?, count.parse().ok()?))
        };
        text.split(',')
            .filter(|item| !item.is_empty())
            .map(|item| pair(item).ok_or_else(|| format!("{key}={text}")))
            .collect()
    }
}

impl FromStr for Record {
    type Err = String;

    /// `Err` says what is wrong with the line.
    fn from_str(line: &str) -> Result<Self, String> {
        let rest = line
            .strip_prefix(TAG)
            .and_then(|rest| rest.strip_prefix(' '))
            .ok_or("not a zc-torture record")?;
        let (kind, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        if kind == "error" {
            let message = rest.strip_prefix("msg=").ok_or("no msg")?;
            return Ok(Self::Error {
                message: message.to_owned(),
            });
        }
        let fields = rest
            .split(' ')
            .filter(|field| !field.is_empty())
            .map(|field| field.split_once('=').ok_or(format!("no value in {field}")))
            .collect::<Result<Vec<_>, _>>()?;
        let f = Fields(fields);
        match kind {
            "start" => {
                let proto: u32 = f.number("proto")?;
                if proto != PROTO {
                    return Err(format!("protocol {proto}, expected {PROTO}"));
                }
                Ok(Self::Start {
                    version: f.text("version")?.to_owned(),
                    seed: f.number("seed")?,
                    cpus: f.list("cpus")?,
                    isa: f.list("isa")?,
                    paths: f.list("paths")?,
                    patterns: f.list("patterns")?,
                    duration_ms: f.number("duration_ms")?,
                    heartbeat_ms: f.number("heartbeat_ms")?,
                    offset_ms: f.number("offset_ms")?,
                    clock: f.later_text("clock"),
                    deepest: f.later_text("deepest"),
                    sweep_mib: f.later_number("sweep_mib")?,
                    sweep_wanted_mib: f.later_number("sweep_wanted_mib")?,
                })
            }
            "hb" => Ok(Self::Heartbeat {
                seq: f.number("seq")?,
                t_ms: f.number("t_ms")?,
                bursts: f.per_cpu("bursts")?,
                blocks: f.number("blocks")?,
                slow: f.number("slow")?,
                skipped: f.number("skipped")?,
            }),
            "slow" => Ok(Self::Slow {
                cpu: f.number("cpu")?,
                kernel: f.text("kernel")?.to_owned(),
                path: f.text("path")?.to_owned(),
                blocks: f.number("blocks")?,
                expected_us: f.number("expected_us")?,
                actual_us: f.number("actual_us")?,
            }),
            "fault" => Ok(Self::Fault(Fault {
                cpu: f.number("cpu")?,
                kernel: f.text("kernel")?.to_owned(),
                path: f.text("path")?.to_owned(),
                seed: f.number("seed")?,
                burst: f.number("burst")?,
                block: f.number("block")?,
                expected: f.hex("expected")?,
                actual: f.hex("actual")?,
                recheck: f.hex("recheck")?,
            })),
            "stall" => Ok(Self::Stall {
                cpu: f.number("cpu")?,
                silent_ms: f.number("silent_ms")?,
            }),
            "pattern" => Ok(Self::Pattern {
                name: f.text("name")?.to_owned(),
                bursts: f.number("bursts")?,
                skipped: f.number("skipped")?,
                late_us: f.number("late_us")?,
                late_max_us: f.number("late_max_us")?,
                burst_us: f.number("burst_us")?,
                expected_us: f.number("expected_us")?,
                spin_us: f.number("spin_us")?,
                sleep_us: f.number("sleep_us")?,
                clocked: f.later_number("clocked")?,
                top: f.later_number("top")?,
                deep_top: f.later_number("deep_top")?,
                peak: f.later_number("peak")?,
                probed: f.later_number("probed")?,
                deep: f.later_number("deep")?,
                probed_us: f.later_number("probed_us")?,
                deep_us: f.later_number("deep_us")?,
            }),
            "idle" => {
                let mut states = Vec::new();
                for (name, value) in f.0.iter().filter(|(key, _)| *key != "cpu") {
                    let us = value.parse().map_err(|_| format!("{name}={value}"))?;
                    states.push(((*name).to_owned(), us));
                }
                Ok(Self::Idle {
                    cpu: f.number("cpu")?,
                    states,
                })
            }
            "bench" => Ok(Self::Bench {
                warmup_ms: f.number("warmup_ms")?,
                window_us: f.per_cpu("window_us")?,
                rate: f.per_cpu("rate")?,
            }),
            "end" => {
                let reason = f.text("reason")?;
                Ok(Self::End {
                    reason: Reason::ALL
                        .into_iter()
                        .find(|r| r.name() == reason)
                        .ok_or_else(|| format!("reason={reason}"))?,
                    t_ms: f.number("t_ms")?,
                    bursts: f.per_cpu("bursts")?,
                    blocks: f.per_cpu("blocks")?,
                    faults: f.number("faults")?,
                    slow: f.number("slow")?,
                    skipped: f.per_cpu("skipped")?,
                    cpu_ms: f.number("cpu_ms")?,
                })
            }
            other => Err(format!("unknown record {other}")),
        }
    }
}

/// Every record of `stdout`, or the first line that is not one and why.
pub fn parse(stdout: &str) -> Result<Vec<Record>, (String, String)> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.parse().map_err(|why: String| (line.to_owned(), why)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_survives_the_line_it_is_written_as() {
        let per_cpu = vec![(0, 1523), (17, 0)];
        let records = vec![
            Record::Start {
                version: "0.1.0".into(),
                seed: u64::MAX,
                cpus: vec![0, 17],
                isa: vec![],
                paths: vec!["muldiv/scalar".into(), "aes/vaes512".into()],
                patterns: vec!["boot".into()],
                duration_ms: 0,
                heartbeat_ms: 1000,
                offset_ms: 20_000,
                clock: "aperf".into(),
                deepest: "C3".into(),
                sweep_mib: 128,
                sweep_wanted_mib: 256,
            },
            Record::Heartbeat {
                seq: 3,
                t_ms: 3000,
                bursts: per_cpu.clone(),
                blocks: 99,
                slow: 1,
                skipped: 2,
            },
            Record::Slow {
                cpu: 17,
                kernel: "aes".into(),
                path: "vaes512".into(),
                blocks: 4,
                expected_us: 21,
                actual_us: 30_211,
            },
            Record::Fault(Fault {
                cpu: 17,
                kernel: "fma".into(),
                path: "avx2".into(),
                seed: 255,
                burst: 0,
                block: 3,
                expected: 0x0000_0000_dead_beef,
                actual: u64::MAX,
                recheck: 1,
            }),
            Record::Stall {
                cpu: 0,
                silent_ms: 10_004,
            },
            Record::Error {
                message: "cannot pin a worker to CPU 5: Invalid argument (os error 22)".into(),
            },
            Record::Pattern {
                name: "boot".into(),
                bursts: 30,
                skipped: 2,
                late_us: 5400,
                late_max_us: 410,
                burst_us: 1200,
                expected_us: 1100,
                spin_us: 0,
                sleep_us: 4_000_000,
                clocked: 29,
                top: 21,
                deep_top: 17,
                peak: 5712,
                probed: 28,
                deep: 24,
                probed_us: 3_900_000,
                deep_us: 3_610_000,
            },
            Record::Idle {
                cpu: 17,
                states: vec![("POLL".into(), 12), ("C3".into(), 3_529_120)],
            },
            Record::Bench {
                warmup_ms: 3000,
                window_us: per_cpu.clone(),
                rate: per_cpu.clone(),
            },
            Record::End {
                reason: Reason::Signal,
                t_ms: 4012,
                bursts: per_cpu.clone(),
                blocks: per_cpu.clone(),
                faults: 0,
                slow: 3,
                skipped: per_cpu,
                cpu_ms: 1234,
            },
        ];
        let text: String = records.iter().map(|r| format!("{r}\n")).collect();
        assert_eq!(parse(&text), Ok(records));
        // the lines of a version before the clock and idle evidence still read
        let earlier = "zct pattern name=boot bursts=30 skipped=0 late_us=5400 late_max_us=410 \
                       burst_us=1200 expected_us=1100 spin_us=0 sleep_us=4000000";
        match earlier.parse::<Record>() {
            Ok(Record::Pattern {
                bursts: 30,
                clocked: 0,
                top: 0,
                probed: 0,
                ..
            }) => {}
            other => panic!("{other:?}"),
        }
        // a judge must not read anything else as a record
        for line in [
            "zct",
            "zct end",
            "zct end reason=signal",
            "zct hb seq=1 t_ms=1 bursts=0;1 blocks=1 slow=0 skipped=0",
            "zct start proto=2 version=0.1.0 seed=1 cpus=0 isa= paths= patterns= duration_ms=0 heartbeat_ms=1 offset_ms=0",
            "zct pattern name=boot bursts=30 skipped=0 late_us=5400 late_max_us=410 burst_us=1200 expected_us=1100 spin_us=0 sleep_us=4000000 top=many",
            "zct fault cpu=1",
            "zct bench warmup_ms=3000 window_us=0:17000000 rate=0:268113.5",
            "zct party",
            "[Worker #1] Worker starting",
        ] {
            assert!(line.parse::<Record>().is_err(), "{line:?} parsed");
        }
    }
}
