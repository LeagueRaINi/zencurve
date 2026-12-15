//! The kernels as they run on a core under test: every path of a kernel computes the same
//! digest from the same seed, and that digest is the embedded answer.

mod wide;

use crate::reference;
use crate::spec::{
    CHASE_ENTRIES, CHASE_HOPS, COPY_WORDS, DATA_WORDS, Kernel, chase_next, data_word, fold_all,
    mem_inputs,
};

/// A worker's memory for the `mem` kernel: 168 KiB, so that two SMT siblings together stay
/// inside the smallest L2 of the supported CPUs (512 KiB) and the kernel loads the core's
/// own cache instead of turning into a memory test.
#[derive(Debug)]
pub struct Arena {
    /// `chase[i]` is the entry to visit after `i`.
    chase: Vec<u32>,
    data: Vec<u64>,
    scratch: Vec<u64>,
}

impl Arena {
    pub fn new() -> Self {
        Self {
            chase: (0..CHASE_ENTRIES as u32).map(chase_next).collect(),
            data: (0..DATA_WORDS).map(data_word).collect(),
            scratch: vec![0; COPY_WORDS],
        }
    }
}

impl Default for Arena {
    fn default() -> Self {
        Self::new()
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
    ];
    paths.extend(wide::paths());
    paths.sort_by_key(|path| path.kernel.row());
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::SEEDS;

    /// The test that keeps a compiler or intrinsics mistake from shipping as
    /// "instability": on a CPU that is presumed sound, every path must reproduce the table.
    #[test]
    fn every_path_of_every_kernel_reproduces_the_embedded_answers() {
        let paths = paths();
        let mut arena = Arena::new();
        for path in &paths {
            for seed in 0..SEEDS {
                let got = path.run(&mut arena, seed);
                let want = crate::expected(path.kernel, seed);
                assert_eq!(Some(got), want, "{} seed {seed}", path.label());
            }
        }
        for kernel in Kernel::ALL {
            let tested = paths.iter().filter(|p| p.kernel == kernel).count();
            assert!(tested > 0, "{} has no path on this CPU", kernel.name());
        }
        // 22 on a CPU with AVX-512, VAES, VPCLMULQDQ and SHA (Zen 4 and later)
        eprintln!(
            "{} of 22 paths exist on this CPU and were tested",
            paths.len()
        );
    }
}
