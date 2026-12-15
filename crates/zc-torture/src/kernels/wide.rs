//! The paths that differ from the reference in the instructions they execute: 128-, 256-
//! and 512-bit vectors, fused multiply-add, and the AES, carry-less multiply and SHA
//! instructions.
//!
//! The lane kernels are written once (the `*_body!` macros) over a small vocabulary that
//! each width module (`w128`, `w256`, `w512`) spells with its own intrinsics. Lanes are
//! independent, so a narrower path walks the same lanes in more groups; two vectors per
//! variable keep two dependency chains in flight at every width.

#![allow(unsafe_code)]

use std::arch::x86_64::{
    _mm_add_epi32, _mm_alignr_epi8, _mm_blend_epi16, _mm_extract_epi32, _mm_set_epi32,
    _mm_sha256msg1_epu32, _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32, _mm_shuffle_epi32,
};

use super::Path;
use crate::reference::sha_chain;
use crate::spec::{
    AES_ITERS, AES_KEYS, BLOCKS, CLMUL_ITERS, FDIV_ITERS, FDIV_NUMERATOR, FMA_DECAY, FMA_ITERS,
    Kernel, LANES, SHA_K, VINT_ITERS, aes_inputs, clmul_inputs, fold, fold_all, fp_lanes,
    vint_lanes,
};

/// Functions compiled for `$feature`, inlined into the kernels that have it.
macro_rules! ops {
    ($feature:literal: $(fn $name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)? $body:block)*) => {
        $(
            #[inline]
            #[target_feature(enable = $feature)]
            pub fn $name($($arg: $ty),*) $(-> $ret)? $body
        )*
    };
}

mod w128 {
    use std::arch::x86_64::*;

    pub type F = __m128d;
    pub type I = __m128i;
    /// 64-bit lanes per vector.
    pub const LANES: usize = 2;

    ops! { "sse2":
        fn ldi(v: &[u64]) -> I { _mm_set_epi64x(v[1].cast_signed(), v[0].cast_signed()) }
        fn sti(v: I, out: &mut [u64]) {
            out[0] = _mm_cvtsi128_si64(v).cast_unsigned();
            out[1] = _mm_cvtsi128_si64(_mm_unpackhi_epi64(v, v)).cast_unsigned();
        }
        fn ldf(v: &[f64]) -> F { _mm_set_pd(v[1], v[0]) }
        fn splat(x: f64) -> F { _mm_set1_pd(x) }
        fn zero() -> I { _mm_setzero_si128() }
        fn bits(x: F) -> I { _mm_castpd_si128(x) }
        fn pair(low: u64, high: u64) -> I { _mm_set_epi64x(high.cast_signed(), low.cast_signed()) }
        fn add64(a: I, b: I) -> I { _mm_add_epi64(a, b) }
        fn sub64(a: I, b: I) -> I { _mm_sub_epi64(a, b) }
        fn add32(a: I, b: I) -> I { _mm_add_epi32(a, b) }
        fn xor(a: I, b: I) -> I { _mm_xor_si128(a, b) }
        fn mulu32(a: I, b: I) -> I { _mm_mul_epu32(a, b) }
        fn swap32(a: I) -> I { _mm_shuffle_epi32::<0xb1>(a) }
        fn rotl9(a: I) -> I { _mm_or_si128(_mm_slli_epi64::<9>(a), _mm_srli_epi64::<55>(a)) }
        fn rotl23(a: I) -> I { _mm_or_si128(_mm_slli_epi64::<23>(a), _mm_srli_epi64::<41>(a)) }
        fn srl29(a: I) -> I { _mm_srli_epi64::<29>(a) }
        fn mulf(a: F, b: F) -> F { _mm_mul_pd(a, b) }
        fn addf(a: F, b: F) -> F { _mm_add_pd(a, b) }
        fn subf(a: F, b: F) -> F { _mm_sub_pd(a, b) }
        fn divf(a: F, b: F) -> F { _mm_div_pd(a, b) }
        fn sqrtf(a: F) -> F { _mm_sqrt_pd(a) }
    }
    ops! { "fma":
        fn fmadd(a: F, b: F, c: F) -> F { _mm_fmadd_pd(a, b, c) }
        fn fnmadd(a: F, b: F, c: F) -> F { _mm_fnmadd_pd(a, b, c) }
    }
    ops! { "sse2,aes":
        fn aesenc(state: I, key: I) -> I { _mm_aesenc_si128(state, key) }
        fn aesdec(state: I, key: I) -> I { _mm_aesdec_si128(state, key) }
    }
    ops! { "sse2,pclmulqdq":
        fn clmul_low(a: I, b: I) -> I { _mm_clmulepi64_si128::<0x00>(a, b) }
        fn clmul_high(a: I, b: I) -> I { _mm_clmulepi64_si128::<0x11>(a, b) }
    }
}

mod w256 {
    use std::arch::x86_64::*;

    pub type F = __m256d;
    pub type I = __m256i;
    pub const LANES: usize = 4;

    ops! { "avx2":
        fn ldi(v: &[u64]) -> I {
            let [a, b, c, d] = [v[0], v[1], v[2], v[3]].map(u64::cast_signed);
            _mm256_set_epi64x(d, c, b, a)
        }
        fn sti(v: I, out: &mut [u64]) {
            out[0] = _mm256_extract_epi64::<0>(v).cast_unsigned();
            out[1] = _mm256_extract_epi64::<1>(v).cast_unsigned();
            out[2] = _mm256_extract_epi64::<2>(v).cast_unsigned();
            out[3] = _mm256_extract_epi64::<3>(v).cast_unsigned();
        }
        fn ldf(v: &[f64]) -> F { _mm256_set_pd(v[3], v[2], v[1], v[0]) }
        fn splat(x: f64) -> F { _mm256_set1_pd(x) }
        fn zero() -> I { _mm256_setzero_si256() }
        fn bits(x: F) -> I { _mm256_castpd_si256(x) }
        fn pair(low: u64, high: u64) -> I {
            let (low, high) = (low.cast_signed(), high.cast_signed());
            _mm256_set_epi64x(high, low, high, low)
        }
        fn add64(a: I, b: I) -> I { _mm256_add_epi64(a, b) }
        fn sub64(a: I, b: I) -> I { _mm256_sub_epi64(a, b) }
        fn add32(a: I, b: I) -> I { _mm256_add_epi32(a, b) }
        fn xor(a: I, b: I) -> I { _mm256_xor_si256(a, b) }
        fn mulu32(a: I, b: I) -> I { _mm256_mul_epu32(a, b) }
        fn swap32(a: I) -> I { _mm256_shuffle_epi32::<0xb1>(a) }
        fn rotl9(a: I) -> I {
            _mm256_or_si256(_mm256_slli_epi64::<9>(a), _mm256_srli_epi64::<55>(a))
        }
        fn rotl23(a: I) -> I {
            _mm256_or_si256(_mm256_slli_epi64::<23>(a), _mm256_srli_epi64::<41>(a))
        }
        fn srl29(a: I) -> I { _mm256_srli_epi64::<29>(a) }
        fn mulf(a: F, b: F) -> F { _mm256_mul_pd(a, b) }
        fn addf(a: F, b: F) -> F { _mm256_add_pd(a, b) }
        fn subf(a: F, b: F) -> F { _mm256_sub_pd(a, b) }
        fn divf(a: F, b: F) -> F { _mm256_div_pd(a, b) }
        fn sqrtf(a: F) -> F { _mm256_sqrt_pd(a) }
    }
    ops! { "avx2,fma":
        fn fmadd(a: F, b: F, c: F) -> F { _mm256_fmadd_pd(a, b, c) }
        fn fnmadd(a: F, b: F, c: F) -> F { _mm256_fnmadd_pd(a, b, c) }
    }
    ops! { "avx2,vaes":
        fn aesenc(state: I, key: I) -> I { _mm256_aesenc_epi128(state, key) }
        fn aesdec(state: I, key: I) -> I { _mm256_aesdec_epi128(state, key) }
    }
    ops! { "avx2,vpclmulqdq":
        fn clmul_low(a: I, b: I) -> I { _mm256_clmulepi64_epi128::<0x00>(a, b) }
        fn clmul_high(a: I, b: I) -> I { _mm256_clmulepi64_epi128::<0x11>(a, b) }
    }
}

mod w512 {
    use std::arch::x86_64::*;

    pub type F = __m512d;
    pub type I = __m512i;
    pub const LANES: usize = 8;

    ops! { "avx512f":
        fn ldi(v: &[u64]) -> I {
            let [a, b, c, d, e, f, g, h] =
                [v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]].map(u64::cast_signed);
            _mm512_set_epi64(h, g, f, e, d, c, b, a)
        }
        fn sti(v: I, out: &mut [u64]) {
            let halves = [_mm512_castsi512_si256(v), _mm512_extracti64x4_epi64::<1>(v)];
            for (half, out) in halves.into_iter().zip(out.as_chunks_mut::<4>().0) {
                out[0] = _mm256_extract_epi64::<0>(half).cast_unsigned();
                out[1] = _mm256_extract_epi64::<1>(half).cast_unsigned();
                out[2] = _mm256_extract_epi64::<2>(half).cast_unsigned();
                out[3] = _mm256_extract_epi64::<3>(half).cast_unsigned();
            }
        }
        fn ldf(v: &[f64]) -> F { _mm512_set_pd(v[7], v[6], v[5], v[4], v[3], v[2], v[1], v[0]) }
        fn splat(x: f64) -> F { _mm512_set1_pd(x) }
        fn zero() -> I { _mm512_setzero_si512() }
        fn bits(x: F) -> I { _mm512_castpd_si512(x) }
        fn pair(low: u64, high: u64) -> I {
            let (low, high) = (low.cast_signed(), high.cast_signed());
            _mm512_set_epi64(high, low, high, low, high, low, high, low)
        }
        fn add64(a: I, b: I) -> I { _mm512_add_epi64(a, b) }
        fn sub64(a: I, b: I) -> I { _mm512_sub_epi64(a, b) }
        fn add32(a: I, b: I) -> I { _mm512_add_epi32(a, b) }
        fn xor(a: I, b: I) -> I { _mm512_xor_si512(a, b) }
        fn mulu32(a: I, b: I) -> I { _mm512_mul_epu32(a, b) }
        fn swap32(a: I) -> I { _mm512_shuffle_epi32::<0xb1>(a) }
        fn rotl9(a: I) -> I { _mm512_rol_epi64::<9>(a) }
        fn rotl23(a: I) -> I { _mm512_rol_epi64::<23>(a) }
        fn srl29(a: I) -> I { _mm512_srli_epi64::<29>(a) }
        fn mulf(a: F, b: F) -> F { _mm512_mul_pd(a, b) }
        fn addf(a: F, b: F) -> F { _mm512_add_pd(a, b) }
        fn subf(a: F, b: F) -> F { _mm512_sub_pd(a, b) }
        fn divf(a: F, b: F) -> F { _mm512_div_pd(a, b) }
        fn sqrtf(a: F) -> F { _mm512_sqrt_pd(a) }
        fn fmadd(a: F, b: F, c: F) -> F { _mm512_fmadd_pd(a, b, c) }
        fn fnmadd(a: F, b: F, c: F) -> F { _mm512_fnmadd_pd(a, b, c) }
    }
    ops! { "avx512f,vaes":
        fn aesenc(state: I, key: I) -> I { _mm512_aesenc_epi128(state, key) }
        fn aesdec(state: I, key: I) -> I { _mm512_aesdec_epi128(state, key) }
    }
    ops! { "avx512f,vpclmulqdq":
        fn clmul_low(a: I, b: I) -> I { _mm512_clmulepi64_epi128::<0x00>(a, b) }
        fn clmul_high(a: I, b: I) -> I { _mm512_clmulepi64_epi128::<0x11>(a, b) }
    }
}

/// `$entry()`: the path `$kernel/$name` when the CPU has every instruction set in the
/// list, which is also exactly what its `run` is compiled for.
macro_rules! path {
    ($entry:ident: $kernel:ident $name:literal [$($isa:tt),+] $run:item) => {
        fn $entry() -> Option<Path> {
            #[target_feature($(enable = $isa),+)]
            $run
            ($(std::arch::is_x86_feature_detected!($isa))&&+).then_some(Path {
                kernel: Kernel::$kernel,
                name: $name,
                isa: &[$($isa),+],
                // SAFETY: only reachable through this `Path`, which exists when the CPU reported every instruction set `run` is compiled for.
                run: |_, seed| unsafe { run(seed) },
            })
        }
    };
}

/// Each group of lanes run through `$step`, the per-lane digests folded in lane order.
macro_rules! lanes {
    ($w:ident, $total:expr, |$group:ident, $second:ident| $load:expr, |$state:ident, $round:pat_param| $step:block, $iters:expr, $digest:expr) => {{
        let mut out = [0u64; $total];
        for $group in (0..$total).step_by(2 * $w::LANES) {
            let $second = $group + $w::LANES;
            let mut $state = $load;
            for $round in 0..$iters $step
            let h: [$w::I; 2] = $digest;
            $w::sti(h[0], &mut out[$group..]);
            $w::sti(h[1], &mut out[$second..]);
        }
        fold_all(&out)
    }};
}

macro_rules! fma_body {
    ($w:ident, $seed:ident) => {{
        let (start, rate) = fp_lanes(Kernel::Fma, $seed);
        let decay = $w::splat(FMA_DECAY);
        lanes!(
            $w,
            LANES,
            |group, second| (
                [$w::ldf(&start[group..]), $w::ldf(&start[second..])],
                [$w::ldf(&rate[group..]), $w::ldf(&rate[second..])],
                [$w::splat(0.0); 2],
                [$w::zero(); 2],
            ),
            |state, _| {
                let (x, rate, y, h) = &mut state;
                for v in 0..2 {
                    x[v] = $w::mulf(rate[v], $w::fnmadd(x[v], x[v], x[v]));
                    y[v] = $w::fmadd(y[v], decay, x[v]);
                    let sum = $w::add64($w::bits(x[v]), $w::bits(y[v]));
                    h[v] = $w::xor($w::rotl9(h[v]), sum);
                }
            },
            FMA_ITERS,
            state.3
        )
    }};
}

macro_rules! fdiv_body {
    ($w:ident, $seed:ident) => {{
        let (start, rate) = fp_lanes(Kernel::FDiv, $seed);
        let (one, numerator) = ($w::splat(1.0), $w::splat(FDIV_NUMERATOR));
        lanes!(
            $w,
            LANES,
            |group, second| (
                [$w::ldf(&start[group..]), $w::ldf(&start[second..])],
                [$w::ldf(&rate[group..]), $w::ldf(&rate[second..])],
                [one; 2],
                [$w::zero(); 2],
            ),
            |state, _| {
                let (x, rate, y, h) = &mut state;
                for v in 0..2 {
                    x[v] = $w::mulf($w::mulf(rate[v], x[v]), $w::subf(one, x[v]));
                    let root = $w::sqrtf($w::addf(x[v], y[v]));
                    y[v] = $w::divf(numerator, $w::addf(root, x[v]));
                    let sum = $w::add64($w::bits(root), $w::bits(y[v]));
                    h[v] = $w::xor($w::rotl9(h[v]), sum);
                }
            },
            FDIV_ITERS,
            state.3
        )
    }};
}

macro_rules! vint_body {
    ($w:ident, $seed:ident) => {{
        let (a, b) = vint_lanes($seed);
        lanes!(
            $w,
            LANES,
            |group, second| (
                [$w::ldi(&a[group..]), $w::ldi(&a[second..])],
                [$w::ldi(&b[group..]), $w::ldi(&b[second..])],
                [$w::zero(); 2],
            ),
            |state, _| {
                let (a, b, h) = &mut state;
                for v in 0..2 {
                    let product = $w::mulu32(a[v], b[v]);
                    a[v] = $w::xor($w::add64($w::rotl23(a[v]), product), b[v]);
                    let mixed = $w::sub64(b[v], $w::swap32(a[v]));
                    b[v] = $w::add32(mixed, $w::srl29(product));
                    h[v] = $w::xor($w::rotl9(h[v]), $w::add64(a[v], b[v]));
                }
            },
            VINT_ITERS,
            state.2
        )
    }};
}

macro_rules! aes_body {
    ($w:ident, $seed:ident) => {{
        let (start, keys) = aes_inputs($seed);
        let mut round_keys = [$w::zero(); AES_KEYS];
        for (slot, key) in round_keys.iter_mut().zip(keys) {
            *slot = $w::pair(key[0], key[1]);
        }
        lanes!(
            $w,
            2 * BLOCKS,
            |group, second| [$w::ldi(&start[group..]), $w::ldi(&start[second..])],
            |state, round| {
                let encrypt = round_keys[round % AES_KEYS];
                let decrypt = round_keys[(round + 7) % AES_KEYS];
                for block in &mut state {
                    *block = $w::aesdec($w::aesenc(*block, encrypt), decrypt);
                }
            },
            AES_ITERS,
            // every round is a bijection of the block: the final blocks are the digest
            state
        )
    }};
}

macro_rules! clmul_body {
    ($w:ident, $seed:ident) => {{
        let inputs = clmul_inputs($seed);
        let key = $w::pair(inputs.key[0], inputs.key[1]);
        let step = $w::pair(inputs.step[0], inputs.step[1]);
        lanes!(
            $w,
            2 * BLOCKS,
            |group, second| (
                [$w::ldi(&inputs.x[group..]), $w::ldi(&inputs.x[second..])],
                [
                    $w::ldi(&inputs.counter[group..]),
                    $w::ldi(&inputs.counter[second..]),
                ],
                [$w::zero(); 2],
            ),
            |state, _| {
                let (x, counter, h) = &mut state;
                for v in 0..2 {
                    let folded = $w::xor($w::clmul_low(x[v], key), $w::clmul_high(x[v], key));
                    counter[v] = $w::add64(counter[v], step);
                    x[v] = $w::xor(folded, counter[v]);
                    h[v] = $w::xor($w::rotl9(h[v]), x[v]);
                }
            },
            CLMUL_ITERS,
            state.2
        )
    }};
}

path!(fma_scalar: Fma "scalar" ["fma"]
fn run(seed: u32) -> u64 {
    // the reference, with the fused multiply-add as one instruction
    let (start, rate) = fp_lanes(Kernel::Fma, seed);
    let mut digest = 0;
    for (start, rate) in start.into_iter().zip(rate) {
        let (mut x, mut y, mut h) = (start, 0.0f64, 0u64);
        for _ in 0..FMA_ITERS {
            x = rate * (-x).mul_add(x, x);
            y = y.mul_add(FMA_DECAY, x);
            h = h.rotate_left(9) ^ x.to_bits().wrapping_add(y.to_bits());
        }
        digest = fold(digest, h);
    }
    digest
});
path!(fma_128: Fma "xmm" ["sse2", "fma"] fn run(seed: u32) -> u64 { fma_body!(w128, seed) });
path!(fma_256: Fma "avx2" ["avx2", "fma"] fn run(seed: u32) -> u64 { fma_body!(w256, seed) });
path!(fma_512: Fma "avx512" ["avx512f"] fn run(seed: u32) -> u64 { fma_body!(w512, seed) });

path!(fdiv_128: FDiv "sse2" ["sse2"] fn run(seed: u32) -> u64 { fdiv_body!(w128, seed) });
path!(fdiv_256: FDiv "avx2" ["avx2"] fn run(seed: u32) -> u64 { fdiv_body!(w256, seed) });
path!(fdiv_512: FDiv "avx512" ["avx512f"] fn run(seed: u32) -> u64 { fdiv_body!(w512, seed) });

path!(vint_128: VInt "sse2" ["sse2"] fn run(seed: u32) -> u64 { vint_body!(w128, seed) });
path!(vint_256: VInt "avx2" ["avx2"] fn run(seed: u32) -> u64 { vint_body!(w256, seed) });
path!(vint_512: VInt "avx512" ["avx512f"] fn run(seed: u32) -> u64 { vint_body!(w512, seed) });

path!(aes_128: Aes "aesni" ["sse2", "aes"] fn run(seed: u32) -> u64 { aes_body!(w128, seed) });
path!(aes_256: Aes "vaes256" ["avx2", "vaes"] fn run(seed: u32) -> u64 { aes_body!(w256, seed) });
path!(aes_512: Aes "vaes512" ["avx512f", "vaes"]
    fn run(seed: u32) -> u64 { aes_body!(w512, seed) });

path!(clmul_128: Clmul "pclmul" ["sse2", "pclmulqdq"]
    fn run(seed: u32) -> u64 { clmul_body!(w128, seed) });
path!(clmul_256: Clmul "vpclmul256" ["avx2", "vpclmulqdq"]
    fn run(seed: u32) -> u64 { clmul_body!(w256, seed) });
path!(clmul_512: Clmul "vpclmul512" ["avx512f", "vpclmulqdq"]
    fn run(seed: u32) -> u64 { clmul_body!(w512, seed) });

path!(sha_ni: Sha "shani" ["sse2", "ssse3", "sse4.1", "sha"]
fn run(seed: u32) -> u64 {
    sha_chain(seed, |state, block| {
        let quad = |w: &[u32]| {
            let [a, b, c, d] = [w[0], w[1], w[2], w[3]].map(u32::cast_signed);
            _mm_set_epi32(d, c, b, a)
        };
        let mut message = [0, 4, 8, 12].map(|at| quad(&block[at..]));
        // the instruction wants the state as (ABEF, CDGH)
        let abcd = _mm_shuffle_epi32::<0xb1>(quad(&state[..4]));
        let efgh = _mm_shuffle_epi32::<0x1b>(quad(&state[4..]));
        let before = [
            _mm_alignr_epi8::<8>(abcd, efgh),
            _mm_blend_epi16::<0xf0>(efgh, abcd),
        ];
        let [mut abef, mut cdgh] = before;
        for group in 0..16 {
            if group >= 4 {
                // four more schedule words from the sixteen before them
                let [w0, w1, w2, w3] = [0, 1, 2, 3].map(|i| message[(group + i) % 4]);
                let partial = _mm_add_epi32(
                    _mm_sha256msg1_epu32(w0, w1),
                    _mm_alignr_epi8::<4>(w3, w2),
                );
                message[group % 4] = _mm_sha256msg2_epu32(partial, w3);
            }
            let words = _mm_add_epi32(message[group % 4], quad(&SHA_K[4 * group..]));
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, words);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32::<0x0e>(words));
        }
        abef = _mm_add_epi32(abef, before[0]);
        cdgh = _mm_add_epi32(cdgh, before[1]);
        let feba = _mm_shuffle_epi32::<0x1b>(abef);
        let dchg = _mm_shuffle_epi32::<0xb1>(cdgh);
        let halves = [
            _mm_blend_epi16::<0xf0>(feba, dchg),
            _mm_alignr_epi8::<8>(dchg, feba),
        ];
        for (half, out) in halves.into_iter().zip(state.as_chunks_mut::<4>().0) {
            out[0] = _mm_extract_epi32::<0>(half).cast_unsigned();
            out[1] = _mm_extract_epi32::<1>(half).cast_unsigned();
            out[2] = _mm_extract_epi32::<2>(half).cast_unsigned();
            out[3] = _mm_extract_epi32::<3>(half).cast_unsigned();
        }
    })
});

/// The instruction-set paths this CPU has.
pub(super) fn paths() -> Vec<Path> {
    [
        sha_ni(),
        fma_scalar(),
        fma_128(),
        fma_256(),
        fma_512(),
        fdiv_128(),
        fdiv_256(),
        fdiv_512(),
        vint_128(),
        vint_256(),
        vint_512(),
        aes_128(),
        aes_256(),
        aes_512(),
        clmul_128(),
        clmul_256(),
        clmul_512(),
    ]
    .into_iter()
    .flatten()
    .collect()
}
