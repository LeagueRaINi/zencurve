//! The kernels as they run on a core under test: every path of a kernel computes the same
//! digest from the same seed, and that digest is the embedded answer.

mod wide;

use std::collections::TryReserveError;
use std::sync::Arc;

use crate::reference;
use crate::spec::{
    CHASE_ENTRIES, CHASE_HOPS, COPY_WORDS, DATA_WORDS, Kernel, SWEEP_COPY, SWEEP_HOPS,
    SWEEP_STAGES, chase_next, data_word, fold, fold_all, mem_inputs, sweep_inputs, sweep_next,
};

/// The table of the `sweep` kernel: `2^bits` entries, written once and then only read,
/// shared by the workers of a process.
#[derive(Debug)]
pub struct SweepTable {
    bits: u32,
    /// `entries[i]` is the entry to visit after `i`.
    entries: Vec<u32>,
}

impl SweepTable {
    /// `Err` when the memory cannot be had: refused here, not killed later by an
    /// allocation failure that would look like a crash.
    pub fn new(bits: u32) -> Result<Self, TryReserveError> {
        let mut entries = Vec::new();
        entries.try_reserve_exact(1 << bits)?;
        entries.extend((0..1u32 << bits).map(|index| sweep_next(index, bits)));
        Ok(Self { bits, entries })
    }

    pub fn bits(&self) -> u32 {
        self.bits
    }
}

/// A worker's memory. For the `mem` kernel 168 KiB, so that two SMT siblings together
/// stay inside the smallest L2 of the supported CPUs (512 KiB) and the kernel loads the
/// core's own cache instead of turning into a memory test; for the `sweep` kernel, which
/// is meant to be one, the process's table.
#[derive(Debug)]
pub struct Arena {
    /// `chase[i]` is the entry to visit after `i`.
    chase: Vec<u32>,
    data: Vec<u64>,
    scratch: Vec<u64>,
    /// Absent in a run whose paths leave the sweep out (the benchmark).
    sweep: Option<Arc<SweepTable>>,
    sweep_scratch: Vec<u32>,
}

impl Arena {
    pub fn new(sweep: Option<Arc<SweepTable>>) -> Self {
        Self {
            chase: (0..CHASE_ENTRIES as u32).map(chase_next).collect(),
            data: (0..DATA_WORDS).map(data_word).collect(),
            scratch: vec![0; COPY_WORDS],
            sweep,
            sweep_scratch: vec![0; SWEEP_COPY],
        }
    }

    /// The size of the sweep table, as `expected` takes it.
    pub fn sweep_bits(&self) -> u32 {
        self.sweep.as_ref().map_or(0, |table| table.bits)
    }
}

/// Follow the chase table (each load depends on the one before, most of them L2 hits),
/// then copy a window of the data, compare the copy, rewrite it in place and sum it.
fn mem(arena: &mut Arena, seed: u32) -> u64 {
    let inputs = mem_inputs(seed);
    let (mut index, mut path) = (inputs.start, 0u64);
    for _ in 0..CHASE_HOPS {
        index = arena.chase[index as usize];
        path = path.rotate_left(5) ^ u64::from(index);
    }
    let source = &arena.data[inputs.offset..inputs.offset + COPY_WORDS];
    arena.scratch.copy_from_slice(source);
    let same = arena.scratch == source;
    let mut sum = 0u64;
    for word in &mut arena.scratch {
        *word ^= inputs.salt;
        sum = sum.rotate_left(1).wrapping_add(*word);
    }
    fold_all(&[path, sum, u64::from(same)])
}

/// Chase the sweep table in windows of L1, L2, L3 and RAM size (each load depends on
/// the one before), then copy a window of the table, compare the copy and sum it.
fn sweep(arena: &mut Arena, seed: u32) -> u64 {
    // only a run without the sweep's path has no table (see `Arena::sweep`); a digest of
    // zero would be reported as a wrong answer, not passed
    let Some(table) = arena.sweep.as_deref() else {
        return 0;
    };
    let (bits, entries) = (table.bits, &table.entries);
    let inputs = sweep_inputs(seed, bits);
    let mut digest = 0;
    for (stage, start) in SWEEP_STAGES.into_iter().chain([bits]).zip(inputs.starts) {
        let mask = (1u32 << stage) - 1;
        let (mut index, mut path) = (start & mask, 0u64);
        for _ in 0..SWEEP_HOPS {
            index = entries[index as usize] & mask;
            path = path.rotate_left(5) ^ u64::from(index);
        }
        digest = fold(digest, path);
    }
    let source = &entries[inputs.offset..inputs.offset + SWEEP_COPY];
    arena.sweep_scratch.copy_from_slice(source);
    let same = arena.sweep_scratch == source;
    let mut sum = 0u64;
    for entry in &arena.sweep_scratch {
        sum = sum
            .rotate_left(1)
            .wrapping_add(u64::from(entry ^ inputs.salt));
    }
    fold_all(&[digest, sum, u64::from(same)])
}

/// One way to run a kernel on this CPU.
#[derive(Debug, Clone, Copy)]
pub struct Path {
    pub kernel: Kernel,
    /// `scalar`, or the instruction set that sets this path apart.
    pub name: &'static str,
    /// Instruction sets beyond the x86-64 baseline this path executes.
    pub isa: &'static [&'static str],
    run: fn(&mut Arena, u32) -> u64,
}

impl Path {
    /// The digest of block `seed`.
    pub fn run(&self, arena: &mut Arena, seed: u32) -> u64 {
        (self.run)(arena, seed)
    }

    /// `kernel/path`, as the output names it.
    pub fn label(&self) -> String {
        format!("{}/{}", self.kernel.name(), self.name)
    }
}

fn scalar(kernel: Kernel, run: fn(&mut Arena, u32) -> u64) -> Path {
    Path {
        kernel,
        name: "scalar",
        isa: &[],
        run,
    }
}

/// Every path this CPU can execute, kernel by kernel in table order.
pub fn paths() -> Vec<Path> {
    let mut paths = vec![
        scalar(Kernel::MulDiv, |_, seed| reference::muldiv(seed)),
        scalar(Kernel::Sha, |_, seed| reference::sha(seed)),
        scalar(Kernel::FDiv, |_, seed| reference::fdiv(seed)),
        scalar(Kernel::VInt, |_, seed| reference::vint(seed)),
        scalar(Kernel::Mem, mem),
        scalar(Kernel::Sweep, sweep),
    ];
    paths.extend(wide::paths());
    paths.sort_by_key(|path| path.kernel.row());
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{SEEDS, SWEEP_BITS};

    /// The test that keeps a compiler or intrinsics mistake from shipping as
    /// "instability": on a CPU that is presumed sound, every path must reproduce the table,
    /// the sweep with a table of every size.
    #[test]
    fn every_path_of_every_kernel_reproduces_the_embedded_answers() {
        let paths = paths();
        for (size, bits) in SWEEP_BITS.into_iter().enumerate() {
            let table = SweepTable::new(bits).expect("memory for the sweep table");
            let mut arena = Arena::new(Some(Arc::new(table)));
            // every path once, then only the one that depends on the size
            let checked = paths
                .iter()
                .filter(|p| size == 0 || p.kernel == Kernel::Sweep);
            for path in checked {
                for seed in 0..SEEDS {
                    let got = path.run(&mut arena, seed);
                    let want = crate::expected(path.kernel, seed, bits);
                    assert_eq!(Some(got), want, "{} seed {seed} bits {bits}", path.label());
                }
            }
        }
        for kernel in Kernel::ALL {
            let tested = paths.iter().filter(|p| p.kernel == kernel).count();
            assert!(tested > 0, "{} has no path on this CPU", kernel.name());
        }
        // 23 on a CPU with AVX-512, VAES, VPCLMULQDQ and SHA (Zen 4 and later)
        eprintln!(
            "{} of 23 paths exist on this CPU and were tested",
            paths.len()
        );
    }
}
