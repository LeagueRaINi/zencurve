//! What every kernel computes: sizes, constants and how a block's inputs follow from its
//! seed. `reference` implements these definitions one value at a time; `kernels` holds
//! the paths that run on a core under test. A block is one run of a kernel from one seed:
//! a few microseconds of work ending in a 64-bit digest with an embedded answer.

/// Answers per kernel: a block's seed is an index below this.
pub const SEEDS: u32 = 256;

/// Independent 64-bit lanes of the floating-point and integer-vector kernels.
pub const LANES: usize = 16;
/// 128-bit blocks of the AES and carry-less kernels, each two `u64` (low, high).
pub const BLOCKS: usize = 8;

pub const MULDIV_ITERS: usize = 256;
pub const SHA_ITERS: usize = 24;
pub const FMA_ITERS: usize = 512;
pub const FDIV_ITERS: usize = 96;
pub const VINT_ITERS: usize = 512;
pub const AES_ITERS: usize = 640;
pub const AES_KEYS: usize = 16;
pub const CLMUL_ITERS: usize = 1024;

/// Decay of the second FMA chain: any constant below one whose mantissa is not trivial.
pub const FMA_DECAY: f64 = 0.618_033_988_75;
/// Numerator of the division chain.
pub const FDIV_NUMERATOR: f64 = 1.5;

/// The pointer-chase table: a single cycle through all of its entries.
pub const CHASE_ENTRIES: usize = 1 << 15;
pub const CHASE_HOPS: usize = 768;
/// The copy source and how much of it one block copies.
pub const DATA_WORDS: usize = 4096;
pub const COPY_WORDS: usize = 1024;

const CHASE_MUL: u32 = 20_077;
const CHASE_ADD: u32 = 12_345;

pub const SHA_IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

#[rustfmt::skip]
pub const SHA_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
    0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
    0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
    0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
    0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
    0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
    0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
];

/// A burst kernel: one row of the answer table. The kernels differ in which part of the
/// core they load, and so in the current they draw and the paths whose timing they need;
/// a burst picks one at random.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kernel {
    /// 64x64 multiplies, 64-bit divisions and a 256-bit carry chain: the scalar integer
    /// multiplier, the iterative divider and the longest adder paths. Scalar only.
    MulDiv,
    /// SHA-256 compressions fed back into their own message. The scalar path is a hash
    /// chain of rotates, adds and logic at high instruction throughput; the other path
    /// is the SHA instructions.
    Sha,
    /// Chaotic double-precision recurrences made of fused multiply-adds: the floating-
    /// point multiplier at full density, as in an FFT, but scalar and at every vector
    /// width, and in bursts.
    Fma,
    /// The same recurrence feeding square roots and divisions: the floating-point
    /// divider, a slow iterative unit that FFT code never uses.
    FDiv,
    /// 64-bit integer lanes (32x32 multiply, add, shift, shuffle): the integer side of
    /// the vector units at each width.
    VInt,
    /// AES encryption and decryption rounds on the AES units (AES-NI, VAES): a datapath
    /// no arithmetic stress test touches.
    Aes,
    /// Carry-less multiply folding, the inner loop of a CRC (PCLMULQDQ, VPCLMULQDQ).
    Clmul,
    /// Pointer chase, then copy, compare and rewrite, all inside the core's L2: load and
    /// store paths and the caches, with the core alternating between waiting on a load
    /// and moving data.
    Mem,
}

impl Kernel {
    pub const ALL: [Self; 8] = [
        Self::MulDiv,
        Self::Sha,
        Self::Fma,
        Self::FDiv,
        Self::VInt,
        Self::Aes,
        Self::Clmul,
        Self::Mem,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::MulDiv => "muldiv",
            Self::Sha => "sha",
            Self::Fma => "fma",
            Self::FDiv => "fdiv",
            Self::VInt => "vint",
            Self::Aes => "aes",
            Self::Clmul => "clmul",
            Self::Mem => "mem",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Row of this kernel in the answer table.
    pub fn row(self) -> usize {
        self as usize
    }
}

/// SplitMix64: every pseudo-random input and every schedule decision comes from one.
#[derive(Debug, Clone)]
pub struct Stream(u64);

impl Stream {
    /// A stream of its own for every distinct `(seed, keys)`.
    pub fn keyed(seed: u64, keys: &[u64]) -> Self {
        let mut stream = Self(seed);
        for key in keys {
            stream.0 = stream.word() ^ key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        stream
    }

    /// The inputs of block `seed` of `kernel`.
    pub fn for_block(kernel: Kernel, seed: u32) -> Self {
        Self::keyed(0x7a63_746f_7274, &[kernel.row() as u64, u64::from(seed)])
    }

    pub fn word(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.word() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.word()) * u128::from(n)) >> 64) as u64
    }

    /// Log-uniform in `[low, high]`: every octave of the range is as likely as any other.
    pub fn log_uniform(&mut self, low: u64, high: u64) -> u64 {
        (low as f64 * (high as f64 / low as f64).powf(self.unit())) as u64
    }
}

/// Order-sensitive digest step.
pub fn fold(digest: u64, value: u64) -> u64 {
    (digest.rotate_left(5) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

pub fn fold_all(values: &[u64]) -> u64 {
    values.iter().fold(0, |digest, value| fold(digest, *value))
}

/// Start values and growth rates of the logistic map `x -> r x (1 - x)`: chaotic for these
/// rates and confined to (0, 1), so no lane ever leaves the normal range.
pub fn fp_lanes(kernel: Kernel, seed: u32) -> ([f64; LANES], [f64; LANES]) {
    let mut stream = Stream::for_block(kernel, seed);
    let mut x = [0.0; LANES];
    let mut rate = [0.0; LANES];
    for (x, rate) in x.iter_mut().zip(&mut rate) {
        *x = 0.25 + 0.5 * stream.unit();
        *rate = 3.6 + 0.39 * stream.unit();
    }
    (x, rate)
}

pub fn vint_lanes(seed: u32) -> ([u64; LANES], [u64; LANES]) {
    let mut stream = Stream::for_block(Kernel::VInt, seed);
    let mut a = [0; LANES];
    let mut b = [0; LANES];
    for (a, b) in a.iter_mut().zip(&mut b) {
        *a = stream.word();
        *b = stream.word();
    }
    (a, b)
}

pub fn sha_message(seed: u32) -> [u32; 16] {
    let mut stream = Stream::for_block(Kernel::Sha, seed);
    let mut message = [0; 16];
    for word in &mut message {
        *word = stream.word() as u32;
    }
    message
}

/// Start blocks and round keys (arbitrary keys, not an AES key schedule).
pub fn aes_inputs(seed: u32) -> ([u64; 2 * BLOCKS], [[u64; 2]; AES_KEYS]) {
    let mut stream = Stream::for_block(Kernel::Aes, seed);
    let mut state = [0; 2 * BLOCKS];
    for word in &mut state {
        *word = stream.word();
    }
    let mut keys = [[0; 2]; AES_KEYS];
    for key in &mut keys {
        *key = [stream.word(), stream.word()];
    }
    (state, keys)
}

/// What one carry-less block starts from.
#[derive(Debug, Clone, Copy)]
pub struct ClmulInputs {
    pub x: [u64; 2 * BLOCKS],
    /// Per-block counters, stepped by `step` before every fold.
    pub counter: [u64; 2 * BLOCKS],
    /// The fold multiplier (low, high).
    pub key: [u64; 2],
    pub step: [u64; 2],
}

pub fn clmul_inputs(seed: u32) -> ClmulInputs {
    let mut stream = Stream::for_block(Kernel::Clmul, seed);
    let mut inputs = ClmulInputs {
        x: [0; 2 * BLOCKS],
        counter: [0; 2 * BLOCKS],
        key: [0; 2],
        step: [0; 2],
    };
    for word in inputs.x.iter_mut().chain(&mut inputs.counter) {
        *word = stream.word();
    }
    inputs.key = [stream.word(), stream.word()];
    inputs.step = [stream.word() | 1, stream.word() | 1];
    inputs
}

/// Where one memory block starts its chase, which part of the data it copies, and the
/// value it rewrites the copy with.
#[derive(Debug, Clone, Copy)]
pub struct MemInputs {
    pub start: u32,
    pub offset: usize,
    pub salt: u64,
}

pub fn mem_inputs(seed: u32) -> MemInputs {
    let mut stream = Stream::for_block(Kernel::Mem, seed);
    MemInputs {
        start: stream.below(CHASE_ENTRIES as u64) as u32,
        offset: stream.below((DATA_WORDS - COPY_WORDS + 1) as u64) as usize,
        salt: stream.word(),
    }
}

/// The entry the chase table holds at `index`: a full-period linear congruence, so the
/// reference can follow the chain without the table.
pub fn chase_next(index: u32) -> u32 {
    index.wrapping_mul(CHASE_MUL).wrapping_add(CHASE_ADD) & (CHASE_ENTRIES as u32 - 1)
}

/// The copy source at word `index`.
pub fn data_word(index: usize) -> u64 {
    Stream::keyed(0x6461_7461, &[index as u64]).word()
}
