//! The binary from the outside: what it prints and how it exits.

use std::process::Command;
use std::time::{Duration, Instant};

use zc_torture::cpus;
use zc_torture::protocol::{
    self, EXIT_CLEAN, EXIT_FAULT, EXIT_INTERNAL, EXIT_STALL, Reason, Record,
};
use zc_torture::run::monotonic_ns;
use zc_torture::schedule::{Pattern, Phase, Schedule};
use zc_torture::spec::Kernel;

struct Ran {
    code: Option<i32>,
    records: Vec<Record>,
    wall: Duration,
}

fn torture(args: &[&str]) -> Ran {
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_zc-torture"))
        .args(args)
        .output()
        .expect("zc-torture starts");
    let wall = started.elapsed();
    let stdout = String::from_utf8(output.stdout).expect("stdout is text");
    let records =
        protocol::parse(&stdout).unwrap_or_else(|(line, why)| panic!("{why} in {line:?}"));
    Ran {
        code: output.status.code(),
        records,
        wall,
    }
}

/// The CPUs this test process may use; each test takes its own from the end or the
/// start, so that the tests disturb each other's timing as little as possible.
fn allowed() -> Vec<u32> {
    cpus::allowed().expect("affinity mask")
}

fn list(cpus: &[u32]) -> String {
    let cpus: Vec<String> = cpus.iter().map(u32::to_string).collect();
    cpus.join(",")
}

#[test]
fn an_injected_fault_is_reported_with_its_block_and_ends_the_run() {
    let cpu = *allowed().last().expect("a CPU");
    let cpu_arg = cpu.to_string();
    let ran = torture(&[
        "--cpus",
        &cpu_arg,
        "--seed",
        "5",
        "--duration",
        "30",
        "--inject-fault",
        "clmul@300",
    ]);
    assert_eq!(ran.code, Some(EXIT_FAULT));
    assert!(ran.wall < Duration::from_secs(10), "{:?}", ran.wall);
    let mut faults = Vec::new();
    for record in &ran.records {
        if let Record::Fault(fault) = record {
            faults.push(fault);
        }
    }
    let [fault] = faults.as_slice() else {
        panic!("one fault expected: {faults:?}");
    };
    let answer = zc_torture::expected(Kernel::Clmul, fault.seed, 0).expect("an answer");
    assert_eq!(
        (
            fault.cpu,
            fault.kernel.as_str(),
            fault.expected,
            fault.actual
        ),
        (cpu, "clmul", answer, answer ^ 1),
        "{fault:?}"
    );
    // the bit was flipped in the result, not in the core: computed again, it is right
    assert_eq!(fault.recheck, answer);
    assert!(fault.burst > 0 && fault.path.contains("clmul"), "{fault:?}");
    assert!(
        matches!(
            ran.records.last(),
            Some(Record::End {
                reason: Reason::Fault,
                faults: 1,
                ..
            })
        ),
        "{:?}",
        ran.records.last()
    );
}

#[test]
fn a_run_on_one_cpu_and_on_an_smt_pair_ends_cleanly_at_its_duration() {
    let allowed = allowed();
    let slots = cpus::slots(&allowed);
    let pair = slots.iter().find_map(|second| {
        let first = slots
            .iter()
            .find(|s| s.core == second.core && s.sibling == 0)?;
        (second.sibling == 1).then_some(vec![first.cpu, second.cpu])
    });
    if pair.is_none() {
        eprintln!("NOT TESTED: no SMT pair in the affinity mask");
    }
    for cpus in [Some(vec![allowed[0]]), pair].into_iter().flatten() {
        let ran = torture(&["--duration", "2", "--seed", "11", "--cpus", &list(&cpus)]);
        assert_eq!(ran.code, Some(EXIT_CLEAN), "{cpus:?}");
        let Some(Record::End {
            reason: Reason::Duration,
            t_ms,
            bursts,
            blocks,
            faults: 0,
            ..
        }) = ran.records.last()
        else {
            panic!("{cpus:?}: {:?}", ran.records.last());
        };
        assert!((2000..2500).contains(t_ms), "{cpus:?}: ended at {t_ms} ms");
        assert!(ran.wall < Duration::from_secs(3), "{:?}", ran.wall);
        // every CPU worked, and only the CPUs asked for
        let worked: Vec<u32> = bursts.iter().map(|(cpu, _)| *cpu).collect();
        assert_eq!(worked, cpus);
        assert!(
            bursts.iter().chain(blocks).all(|(_, n)| *n > 0),
            "{bursts:?} {blocks:?}"
        );
        let Some(Record::Start {
            cpus: started,
            seed: 11,
            ..
        }) = ran.records.first()
        else {
            panic!("{:?}", ran.records.first());
        };
        assert_eq!(*started, cpus);
        assert!(
            ran.records
                .iter()
                .any(|r| matches!(r, Record::Heartbeat { seq: 1, .. }))
        );
    }
}

/// The share of the run's CPU time in its wall time, per CPU, and the run.
fn busy_share(pattern: &str, cpus: &[u32]) -> (f64, Ran) {
    let ran = torture(&[
        "--duration",
        "3",
        "--patterns",
        pattern,
        "--cpus",
        &list(cpus),
    ]);
    let Some(Record::End { t_ms, cpu_ms, .. }) = ran.records.last() else {
        panic!("{pattern}: {:?}", ran.records.last());
    };
    assert_eq!(ran.code, Some(EXIT_CLEAN), "{pattern}");
    let share = *cpu_ms as f64 / (*t_ms as f64 * cpus.len() as f64);
    (share, ran)
}

#[test]
fn the_mostly_idle_patterns_idle_and_the_busy_one_works() {
    let allowed = allowed();
    let cpus = &allowed[allowed.len() / 2..][..2.min(allowed.len() / 2).max(1)];
    // CPU time is the kernel's account of the process, not the program's own estimate
    let (boot, _) = busy_share("boot", cpus);
    assert!(boot < 0.05, "boot kept its CPUs {:.1} % busy", 100.0 * boot);
    let (wake, ran) = busy_share("wake", cpus);
    assert!(wake < 0.05, "wake kept its CPUs {:.1} % busy", 100.0 * wake);
    // and it brings the evidence that its bursts ran at the top clock
    let evidence = ran.records.iter().find_map(|record| {
        let Record::Pattern {
            bursts,
            clocked,
            top,
            ..
        } = record
        else {
            return None;
        };
        Some((*bursts, *clocked, *top))
    });
    let Some((bursts, clocked, top)) = evidence else {
        panic!("no pattern record: {:?}", ran.records);
    };
    assert!(
        0 < top && top <= clocked && clocked <= bursts,
        "{top} of {clocked} measured of {bursts} wake bursts at the top clock"
    );
    let (chatter, _) = busy_share("chatter", cpus);
    assert!(
        chatter > 0.10,
        "chatter kept its CPUs only {:.1} % busy",
        100.0 * chatter
    );
}

#[test]
fn a_benchmark_measures_every_cpu_after_the_warmup_and_only_a_clean_run() {
    let allowed = allowed();
    let cpus = &allowed[allowed.len() - 2.min(allowed.len())..];
    let list = list(cpus);
    let bench = |extra: &[&str]| {
        let mut args = vec!["--bench", "--warmup", "500", "--cpus", &list];
        args.extend(extra);
        torture(&args)
    };
    let measurement = |ran: &Ran| {
        let mut found = None;
        for record in &ran.records {
            if let Record::Bench {
                window_us, rate, ..
            } = record
            {
                found = Some((window_us.clone(), rate.clone()));
            }
        }
        found
    };

    let ran = bench(&["--duration", "2"]);
    assert_eq!(ran.code, Some(EXIT_CLEAN));
    let (window_us, rate) = measurement(&ran).expect("a clean benchmark has a bench record");
    let measured: Vec<u32> = rate.iter().map(|(cpu, _)| *cpu).collect();
    assert_eq!(measured, cpus);
    // the window is the run without its warm-up (and the start-up before it)
    for (cpu, us) in &window_us {
        assert!((1_300_000..1_500_000).contains(us), "CPU {cpu}: {us} us");
    }
    // the rate is the work of the window, not of the run: with the warm-up counted in,
    // it would come out a third higher
    let Some(Record::End { blocks, .. }) = ran.records.last() else {
        panic!("{:?}", ran.records.last());
    };
    for ((cpu, rate), (_, blocks)) in rate.iter().zip(blocks) {
        let whole_run = *blocks as f64 / 2.0;
        let ratio = *rate as f64 / whole_run;
        assert!(
            (0.85..1.15).contains(&ratio),
            "CPU {cpu}: {rate}/s of {blocks} blocks"
        );
    }
    // no schedule ran
    let scheduled = |record: &Record| matches!(record, Record::Pattern { .. });
    assert!(!ran.records.iter().any(scheduled));

    // a wrong result ends a benchmark like any run, and nothing is measured
    let faulty = bench(&["--duration", "30", "--inject-fault", "mem@3000"]);
    assert_eq!(faulty.code, Some(EXIT_FAULT));
    assert_eq!(measurement(&faulty), None);
    // stopped inside the warm-up: clean, and nothing measured
    let short = bench(&["--warmup", "5000", "--duration", "1"]);
    assert_eq!(short.code, Some(EXIT_CLEAN));
    assert_eq!(measurement(&short), None);
}

#[test]
fn a_run_given_an_origin_joins_the_schedule_where_it_is() {
    let allowed = allowed();
    let cpu = allowed[allowed.len() / 4];
    let slot = cpus::slots(&[cpu])[0];
    let ms = Duration::from_millis;
    // a schedule that does not begin with chatter and has a long chatter phase later on
    let long_chatter = |seed: u64| {
        let schedule = Schedule::new(seed, &Pattern::ALL);
        let mut phases = schedule.phases();
        let first = phases.next()?;
        let long = |p: &Phase| p.pattern == Pattern::Chatter && p.len >= ms(3200);
        let phase = phases.skip(2).take(8).find(long)?;
        (first.pattern != Pattern::Chatter).then_some((seed, schedule, phase))
    };
    let (seed, schedule, phase) = (1..).find_map(long_chatter).expect("a seed");
    let steps_between = |from: u64, to: u64| {
        let steps = schedule.steps(&phase, slot);
        let inside = steps.filter(|step| (ms(from)..ms(to)).contains(&step.at));
        inside.count() as u64
    };

    // 0.3 s into that phase when the process is spawned, for 2 s
    let into_schedule = phase.start + ms(300);
    let origin = monotonic_ns() - into_schedule.as_nanos() as u64;
    let (cpu, seed, origin) = (cpu.to_string(), seed.to_string(), origin.to_string());
    let ran = torture(&[
        "--cpus",
        &cpu,
        "--seed",
        &seed,
        "--origin",
        &origin,
        "--duration",
        "2",
    ]);
    assert_eq!(ran.code, Some(EXIT_CLEAN));
    let Some(Record::Start { offset_ms, .. }) = ran.records.first() else {
        panic!("{:?}", ran.records.first());
    };
    let spawned_within = ms(*offset_ms).saturating_sub(into_schedule);
    assert!(spawned_within < ms(300), "{spawned_within:?} to spawn it");

    let (mut steps, mut dropped) = (0, 0);
    for record in &ran.records {
        if let Record::Pattern {
            name,
            bursts,
            skipped,
            ..
        } = record
        {
            if name == "chatter" {
                (steps, dropped) = (bursts + skipped, *skipped);
            } else {
                // the phases before the one it joined in are not this run's
                assert_eq!(bursts + skipped, 0, "{name} steps in a chatter phase");
            }
        }
    }
    // the steps of its 2 s, begun up to 0.3 s late; not those of the phase before it
    // joined, neither run nor counted as skipped
    let (least, most) = (steps_between(600, 2300), steps_between(300, 2600));
    assert!(
        (least..=most).contains(&steps),
        "{steps} steps, {least} to {most} expected"
    );
    assert!(dropped * 10 < steps, "{dropped} of {steps} steps skipped");
}

#[test]
fn a_worker_moved_off_its_cpu_ends_the_run_as_an_error() {
    let allowed = allowed();
    let [.., first, second] = allowed.as_slice() else {
        eprintln!("NOT TESTED: fewer than two CPUs in the affinity mask");
        return;
    };
    let child = Command::new(env!("CARGO_BIN_EXE_zc-torture"))
        .args(["--patterns", "chatter", "--duration", "30"])
        .args(["--cpus", &list(&[*first, *second])])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("zc-torture starts");
    std::thread::sleep(Duration::from_millis(500));
    // what the kernel does to a thread whose CPU goes offline: every thread onto `first`
    let mut only_first = rustix::thread::CpuSet::new();
    only_first.set(*first as usize);
    let tasks = std::fs::read_dir(format!("/proc/{}/task", child.id())).expect("its threads");
    for task in tasks.flatten() {
        let tid = task
            .file_name()
            .to_string_lossy()
            .parse()
            .expect("a thread id");
        let tid = rustix::thread::Pid::from_raw(tid).expect("a thread id");
        rustix::thread::sched_setaffinity(Some(tid), &only_first).expect("moved");
    }
    let output = child.wait_with_output().expect("it ends");
    let stdout = String::from_utf8(output.stdout).expect("stdout is text");
    assert_eq!(output.status.code(), Some(EXIT_INTERNAL), "{stdout}");
    let records = protocol::parse(&stdout).expect("records");
    let said = records.iter().any(|record| {
        matches!(record, Record::Error { message }
            if message.contains(&format!("pinned to CPU {second} runs on CPU {first}")))
    });
    assert!(said, "{stdout}");
    assert!(matches!(
        records.last(),
        Some(Record::End {
            reason: Reason::Error,
            ..
        })
    ));
}

#[test]
fn a_worker_that_stops_making_progress_is_a_stall() {
    let cpu = allowed()[0].to_string();
    let ran = torture(&[
        "--cpus",
        &cpu,
        "--patterns",
        "chatter",
        "--inject-stall",
        "20",
        "--stall-timeout",
        "1000",
        "--heartbeat",
        "200",
        "--duration",
        "30",
    ]);
    assert_eq!(ran.code, Some(EXIT_STALL));
    assert!(ran.wall < Duration::from_secs(10), "{:?}", ran.wall);
    let stalled = ran
        .records
        .iter()
        .any(|r| matches!(r, Record::Stall { .. }));
    let ended = matches!(
        ran.records.last(),
        Some(Record::End {
            reason: Reason::Stall,
            ..
        })
    );
    assert!(stalled && ended, "{:?}", ran.records);
}

#[test]
fn a_run_that_cannot_start_says_why_and_exits_with_the_error_code() {
    for args in [
        &["--cpus", "1000"][..],
        &["--expect-cpus", "4096"],
        &["--patterns", "plateau"],
        &["--inject-fault", "aes"],
        &["--stall-timeout", "5"],
        &["--frobnicate", "1"],
    ] {
        let ran = torture(args);
        assert_eq!(ran.code, Some(EXIT_INTERNAL), "{args:?}");
        assert!(
            matches!(ran.records.as_slice(), [Record::Error { .. }]),
            "{args:?}: {:?}",
            ran.records
        );
    }
}
