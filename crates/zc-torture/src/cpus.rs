//! Which CPUs the workers run on: the affinity mask the process was started with (the
//! caller's cpuset decides, this program does not widen it), and the pin of each worker.

use std::fs;
use std::io;
use std::num::NonZeroU64;

use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity, set_current_timer_slack};

/// A worker's place: its CPU, the core that CPU belongs to, its rank among the workers
/// of that core and their number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub cpu: u32,
    /// The lowest CPU number of the core.
    pub core: u32,
    pub sibling: u32,
    pub siblings: u32,
}

/// The CPUs of the affinity mask, ascending.
pub fn allowed() -> io::Result<Vec<u32>> {
    let set = sched_getaffinity(None)?;
    Ok((0..CpuSet::MAX_CPU)
        .filter(|cpu| set.is_set(*cpu))
        .filter_map(|cpu| u32::try_from(cpu).ok())
        .collect())
}

/// Pin the calling thread to `cpu` and make its sleeps end when they are due: the default
/// timer slack of 50 us would stretch every short gap of the schedule.
pub fn pin(cpu: u32) -> io::Result<()> {
    let index = usize::try_from(cpu)
        .ok()
        .filter(|index| *index < CpuSet::MAX_CPU)
        .ok_or_else(|| io::Error::other("CPU number out of range"))?;
    let mut set = CpuSet::new();
    set.set(index);
    sched_setaffinity(None, &set)?;
    set_current_timer_slack(NonZeroU64::new(1))?;
    Ok(())
}

/// `"0,2-3"` as CPU numbers, ascending and without repeats.
pub fn parse_list(text: &str) -> Option<Vec<u32>> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',') {
        match part.split_once('-') {
            Some((low, high)) => {
                let (low, high) = (low.parse::<u32>().ok()?, high.parse::<u32>().ok()?);
                if low > high || high - low > 4096 {
                    return None;
                }
                cpus.extend(low..=high);
            }
            None => cpus.push(part.parse().ok()?),
        }
    }
    cpus.sort_unstable();
    cpus.dedup();
    Some(cpus)
}

/// The lowest CPU sharing a core with `cpu`; `cpu` itself when the kernel does not say.
fn core_of(cpu: u32) -> u32 {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    fs::read_to_string(path)
        .ok()
        .and_then(|list| parse_list(&list)?.first().copied())
        .unwrap_or(cpu)
}

/// How long `cpu` has spent in each of its cpuidle states since boot (name,
/// microseconds); empty without a cpuidle driver.
pub fn idle_residency(cpu: u32) -> Vec<(String, u64)> {
    let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cpuidle");
    let mut states = Vec::new();
    for index in 0.. {
        let state = format!("{dir}/state{index}");
        let (Ok(name), Ok(time)) = (
            fs::read_to_string(format!("{state}/name")),
            fs::read_to_string(format!("{state}/time")),
        ) else {
            break;
        };
        let Ok(us) = time.trim().parse() else { break };
        let name = name
            .trim()
            .replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
        states.push((name, us));
    }
    states
}

/// One slot per CPU: SMT siblings share a `core` and are ranked 0, 1.
pub fn slots(cpus: &[u32]) -> Vec<Slot> {
    let mut slots: Vec<Slot> = Vec::with_capacity(cpus.len());
    for &cpu in cpus {
        let core = core_of(cpu);
        let sibling = slots.iter().filter(|slot| slot.core == core).count();
        slots.push(Slot {
            cpu,
            core,
            sibling: u32::try_from(sibling).unwrap_or(u32::MAX),
            siblings: 0,
        });
    }
    let cores: Vec<u32> = slots.iter().map(|slot| slot.core).collect();
    for slot in &mut slots {
        let siblings = cores.iter().filter(|core| **core == slot.core).count();
        slot.siblings = u32::try_from(siblings).unwrap_or(u32::MAX);
    }
    slots
}

/// The CPUs that are online, whatever the affinity mask.
pub fn online() -> Option<Vec<u32>> {
    parse_list(&fs::read_to_string("/sys/devices/system/cpu/online").ok()?)
}

/// The kernel's estimate of the memory programs can still take without swapping
/// (`MemAvailable`), in bytes.
pub fn mem_available() -> Option<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let value = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// The largest L3 any of `cpus` sits behind, in bytes; `None` when the kernel does not
/// describe the caches.
pub fn largest_l3(cpus: &[u32]) -> Option<u64> {
    let l3 = |cpu: u32| {
        (0..8).find_map(|index| {
            let dir = format!("/sys/devices/system/cpu/cpu{cpu}/cache/index{index}");
            let level = fs::read_to_string(format!("{dir}/level")).ok()?;
            if level.trim() != "3" {
                return None;
            }
            let size = fs::read_to_string(format!("{dir}/size")).ok()?;
            let size = size.trim();
            let (digits, unit) = match size.strip_suffix('K') {
                Some(kib) => (kib, 1 << 10),
                None => size
                    .strip_suffix('M')
                    .map_or((size, 1), |mib| (mib, 1 << 20)),
            };
            digits.parse::<u64>().ok()?.checked_mul(unit)
        })
    };
    cpus.iter().filter_map(|cpu| l3(*cpu)).max()
}
