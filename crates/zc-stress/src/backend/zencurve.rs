//! zencurve's own workload, `zc-torture`: bursts and idles instead of a sustained load,
//! every result checked against an answer embedded in the binary.
//!
//! The ported backends are judged from the prose of tools written for people. This one
//! speaks a line protocol (`zc_torture::protocol`) and ends with exit codes of its own, so
//! the judgement is a table. Like the others it runs until the runner stops it at the
//! deadline; it answers the runner's SIGTERM with a summary, and only that summary is a
//! pass (DESIGN.md I5):
//!
//! | What the run left behind | Outcome |
//! |---|---|
//! | a `fault` record, or the fault exit code | `Computation`, naming CPU and kernel |
//! | death by an instability signal | `Crashed` |
//! | a line that is not a record | `Apparatus` |
//! | a `stall` record, or the stall exit code | `Apparatus` |
//! | the error exit code (bad arguments, no pin, no answer) | `Unavailable` |
//! | the summary of a clean run, stopped by a signal or at its own duration | `Pass` |
//! | anything else: killed without a summary, a summary that proves nothing, another exit code | `Apparatus` |
//!
//! The runner has the last word on runs it did not stop itself: a `Pass` that ended
//! before the deadline becomes "exited on its own", and an end inside the startup window
//! without evidence against the core is a tool that never worked (`Startup`), as for
//! every backend.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use zc_torture::protocol::{
    EXIT_CLEAN, EXIT_FAULT, EXIT_INTERNAL, EXIT_STALL, EXIT_STOPPED, Fault, Reason, Record,
};

use super::{
    LaunchSpec, Parsed, ReturnCode, StressBackend, StressConfig, crash_signal, is_killed_by_us,
    require_binary,
};

#[derive(Debug, Clone)]
pub struct Zencurve {
    binary: PathBuf,
}

impl Zencurve {
    /// `binary`: the `zc-torture` executable.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

fn wrong_result(fault: &Fault, seed: Option<u64>) -> String {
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
    let schedule = seed.map_or(String::new(), |seed| format!(", schedule seed {seed}"));
    format!(
        "zc-torture: wrong result on CPU {cpu} in kernel {kernel} ({path}): expected \
         {expected:016x}, got {actual:016x}, {repeat} (block seed {block_seed}, burst {burst}, \
         block {block}{schedule})"
    )
}

/// Why the records and the return code do not prove a clean run, if they do not.
fn unproven(records: &[Record], rc: ReturnCode) -> Option<String> {
    let Some(Record::Start { cpus, .. }) = records.first() else {
        return Some("no start line".into());
    };
    let Some(Record::End {
        reason,
        blocks,
        faults,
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
    // A CPU without a verified block was not tested.
    let worked: Vec<u32> = blocks
        .iter()
        .filter(|(_, verified)| *verified > 0)
        .map(|(cpu, _)| *cpu)
        .collect();
    if worked != *cpus {
        return Some(format!(
            "blocks were verified on CPUs {worked:?} of {cpus:?}"
        ));
    }
    None
}

impl StressBackend for Zencurve {
    fn name(&self) -> &'static str {
        "zencurve"
    }

    /// Left to itself `zc-torture` runs on the CPUs of its cpuset until it is stopped,
    /// with a schedule seeded from the clock (every launch a different one; the start
    /// line names the seed, and a failure message repeats it). The heartbeat is slowed
    /// from 1 s: nobody reads it while the tool runs, and the runner keeps only the last
    /// megabytes of a payload's output, which must still begin with the start line.
    fn command(&self, _cfg: &StressConfig, _work_dir: &Path) -> Result<LaunchSpec, String> {
        Ok(LaunchSpec {
            program: require_binary("zc-torture", &self.binary)?,
            args: ["--heartbeat", "5000"].map(OsString::from).to_vec(),
            env: Vec::new(),
        })
    }

    fn parse_output(&self, _work_dir: &Path, stdout: &str, stderr: &str, rc: ReturnCode) -> Parsed {
        // What can be read counts even when a later line cannot: a fault is a fault.
        let lines = stdout.lines().filter(|line| !line.trim().is_empty());
        let (records, garbage): (Vec<_>, Vec<_>) = lines
            .map(|line| line.parse::<Record>().map_err(|why| (line, why)))
            .partition(Result::is_ok);
        let records: Vec<Record> = records.into_iter().flatten().collect();
        let (mut seed, mut fault, mut stall, mut error) = (None, None, None, None);
        for record in &records {
            match record {
                Record::Start { seed: schedule, .. } => seed = Some(*schedule),
                Record::Fault(first) => fault = fault.or(Some(first)),
                Record::Stall { cpu, silent_ms } => stall = stall.or(Some((cpu, silent_ms))),
                Record::Error { message } => error = error.or(Some(message.as_str())),
                Record::Heartbeat { .. }
                | Record::Slow { .. }
                | Record::Pattern { .. }
                | Record::End { .. } => {}
            }
        }
        if let Some(fault) = fault {
            return Parsed::Computation(wrong_result(fault, seed));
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
        if let Some((cpu, silent_ms)) = stall {
            return Parsed::Apparatus(format!(
                "zc-torture: the worker on CPU {cpu} stopped making progress for {silent_ms} ms"
            ));
        }
        if rc == EXIT_STALL {
            return Parsed::Apparatus(
                "zc-torture ended with its stall code; the line that names the worker is missing"
                    .into(),
            );
        }
        if rc == EXIT_INTERNAL {
            let why = error
                .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
                .unwrap_or("it did not say why");
            return Parsed::Unavailable(format!(
                "zc-torture could not run ({}): verdict unavailable",
                why.trim()
            ));
        }
        match unproven(&records, rc) {
            None => Parsed::Pass,
            Some(why) if is_killed_by_us(rc) => Parsed::Apparatus(format!(
                "zc-torture was killed (code {rc}) without proof of a clean run ({why})"
            )),
            Some(why) => Parsed::Apparatus(format!(
                "zc-torture ended with code {rc} without proof of a clean run ({why})"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The records as `zc-torture` prints them.
    fn printed(records: &[Record]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    /// Real 0.1.0 runs in the WSL builder: on CPUs 6-7, stopped by SIGTERM after 3 s; on
    /// CPU 6 with `--seed 7 --inject-fault aes@4000`.
    const SIGTERM: &str = include_str!("../../tests/fixtures/zc-torture-0.1.0-sigterm.stdout.txt");
    const FAULT: &str = include_str!("../../tests/fixtures/zc-torture-0.1.0-fault.stdout.txt");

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

    #[test]
    fn real_output_and_return_code_map_to_one_outcome() {
        // the run without its last line: it was killed before it could summarise
        let unfinished: String = SIGTERM
            .lines()
            .filter(|line| !line.starts_with("zct end"))
            .map(|line| format!("{line}\n"))
            .collect();
        let end = |reason, faults, blocks: &[(u32, u64)]| Record::End {
            reason,
            t_ms: 3000,
            bursts: blocks.to_vec(),
            blocks: blocks.to_vec(),
            faults,
            slow: 0,
            skipped: 0,
            cpu_ms: 900,
        };
        let start = SIGTERM.lines().next().unwrap_or_default();
        let with_end = |end: Record| format!("{start}\n{end}\n");
        let both = [(6, 5000), (7, 4000)];
        let stall = printed(&[Record::Stall {
            cpu: 7,
            silent_ms: 10_000,
        }]);
        let error = printed(&[Record::Error {
            message: "CPU 63 is not in the affinity mask".into(),
        }]);
        let cases: Vec<(String, ReturnCode, Kind)> = vec![
            // stopped by the runner: its own exit code, or the kill arrived as it left
            (SIGTERM.into(), EXIT_STOPPED, Kind::Pass),
            (SIGTERM.into(), -9, Kind::Pass),
            // the summary of a stopped run under the code of a completed one, or of none
            (SIGTERM.into(), EXIT_CLEAN, Kind::Apparatus),
            (SIGTERM.into(), 1, Kind::Apparatus),
            (
                with_end(end(Reason::Duration, 0, &both)),
                EXIT_CLEAN,
                Kind::Pass,
            ),
            // killed by the runner without a summary: nothing proves the run clean
            (unfinished.clone(), -15, Kind::Apparatus),
            (unfinished.clone(), -9, Kind::Apparatus),
            (unfinished.clone(), EXIT_STOPPED, Kind::Apparatus),
            (String::new(), EXIT_STOPPED, Kind::Apparatus),
            // a summary that proves nothing: a CPU without a verified block, a fault count
            (
                with_end(end(Reason::Signal, 0, &[(6, 5000), (7, 0)])),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            (
                with_end(end(Reason::Signal, 0, &[(6, 5000)])),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            (
                with_end(end(Reason::Signal, 1, &both)),
                EXIT_STOPPED,
                Kind::Apparatus,
            ),
            // a wrong result is one whatever happened after it
            (FAULT.into(), EXIT_FAULT, Kind::Computation),
            (FAULT.into(), -11, Kind::Computation),
            (format!("{FAULT}torn li"), -9, Kind::Computation),
            (unfinished.clone(), EXIT_FAULT, Kind::Computation),
            // death by signal; a torn last line does not hide it
            (unfinished.clone(), -11, Kind::Crashed(11)),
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
            (error, EXIT_INTERNAL, Kind::Unavailable),
            (String::new(), EXIT_INTERNAL, Kind::Unavailable),
            (String::new(), 0, Kind::Apparatus),
            (unfinished, 127, Kind::Apparatus),
        ];
        let backend = Zencurve::new("/usr/bin/zc-torture");
        for (n, (stdout, rc, want)) in cases.into_iter().enumerate() {
            let got = backend.parse_output(Path::new("/w"), &stdout, "", rc);
            assert_eq!(kind(&got), want, "case {n}, rc {rc}: {got:?}");
        }
    }

    #[test]
    fn a_wrong_result_names_its_cpu_and_kernel() {
        let backend = Zencurve::new("/usr/bin/zc-torture");
        let Parsed::Computation(message) =
            backend.parse_output(Path::new("/w"), FAULT, "", EXIT_FAULT)
        else {
            panic!("not a wrong result");
        };
        for part in [
            "on CPU 6",
            "kernel aes",
            "right when computed again",
            "schedule seed 7",
        ] {
            assert!(message.contains(part), "{part:?} missing in {message:?}");
        }
    }
}
