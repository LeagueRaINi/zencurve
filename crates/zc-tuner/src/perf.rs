//! The performance check after the tuned benchmark (not upstream). A core whose voltage is
//! too low for its clock can slow that clock itself (clock stretching) while its offset still
//! passes every stability test: it then gains far less clock over stock than the other cores
//! do per step of offset. Each core's single-core gain is compared with the rate its peers
//! gain per count; a core far below it gets a clock check: short single-core benchmarks at
//! its tuned offset again and at shallower offsets, decided on the work done.
//!
//! The constants are first values from one machine: on the owner's 7700X, cores 0-5 gained
//! 5.8-7.0 MHz per count at their tuned values; core 7 at -30 gained 46 MHz where about 195
//! were expected, and drew about 20 W less.

use std::collections::BTreeMap;

use zc_core::{BenchSummary, CoOffset, CoreId};

use crate::{ClockPoint, CorePerf};

/// A peer counts toward the rate only this many counts away from its baseline: a shallow
/// offset gains too little to measure a rate with.
pub(crate) const RATE_MIN_STEPS: u32 = 10;
/// With fewer peers there is no rate, and no check.
pub(crate) const RATE_MIN_PEERS: usize = 2;
/// A core is suspect only when its peers' rate expects at least this gain at its offset...
pub(crate) const SUSPECT_MIN_EXPECTED_MHZ: f64 = 60.0;
/// ...and it gained less than this share of it.
pub(crate) const SUSPECT_GAIN_SHARE: f64 = 0.4;
/// A shallower offset is faster only when it scores more than this share above the tuned one.
pub(crate) const FASTER_SHARE: f64 = 0.01;
/// Scores within this share of the best count as equal speed.
pub(crate) const EQUAL_SHARE: f64 = 0.005;

/// Counts between an offset and the baseline.
pub(crate) fn steps(offset: CoOffset, baseline: CoOffset) -> u32 {
    offset.abs_diff(baseline)
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => values.get(n / 2).copied(),
        _ => Some((values.get(n / 2 - 1)? + values.get(n / 2)?) / 2.0),
    }
}

/// Every core measured alone in both benchmarks, with a clock reading in both: its gain over
/// stock at its tuned benchmark offset (`offsets`), the gain its peers' rate expects there
/// (the median of their gain per count, over the other cores at least [`RATE_MIN_STEPS`]
/// from their baselines, when there are [`RATE_MIN_PEERS`] of them), and whether it is
/// suspect.
pub(crate) fn analyze(
    stock: &BenchSummary,
    tuned: &BenchSummary,
    offsets: &BTreeMap<CoreId, CoOffset>,
    baselines: &BTreeMap<CoreId, CoOffset>,
) -> BTreeMap<CoreId, CorePerf> {
    // (core, tuned offset, steps from the baseline, gain in MHz)
    let measured: Vec<(CoreId, CoOffset, u32, f64)> = tuned
        .single_core
        .iter()
        .filter_map(|(&core, t)| {
            let s = stock.single_core.get(&core)?;
            let gain = f64::from(t.effective_mhz?) - f64::from(s.effective_mhz?);
            let offset = *offsets.get(&core)?;
            let baseline = *baselines.get(&core)?;
            gain.is_finite()
                .then_some((core, offset, steps(offset, baseline), gain))
        })
        .collect();
    measured
        .iter()
        .map(|&(core, offset, core_steps, gain)| {
            let mut rates: Vec<f64> = measured
                .iter()
                .filter(|&&(peer, _, peer_steps, _)| peer != core && peer_steps >= RATE_MIN_STEPS)
                .map(|&(_, _, peer_steps, peer_gain)| peer_gain / f64::from(peer_steps))
                .collect();
            let rate = if rates.len() >= RATE_MIN_PEERS {
                median(&mut rates)
            } else {
                None
            };
            let expected = rate.map(|r| r * f64::from(core_steps));
            let suspect = expected
                .is_some_and(|e| e >= SUSPECT_MIN_EXPECTED_MHZ && gain < SUSPECT_GAIN_SHARE * e);
            let perf = CorePerf {
                offset,
                gain_mhz: gain as f32,
                expected_mhz: expected.map(|e| e as f32),
                suspect,
                clock_check: Vec::new(),
                checked: false,
                recommended: None,
            };
            (core, perf)
        })
        .collect()
}

/// The shallower offsets a clock check measures after the re-run at `tuned`: 3/4, 1/2 and
/// 1/4 of the way from `baseline` to `tuned`, each rounded to the fine step toward the
/// baseline; never the baseline or `tuned` itself, no offset twice, deepest first.
pub(crate) fn shallower_offsets(
    baseline: CoOffset,
    tuned: CoOffset,
    fine_step: i32,
) -> Vec<CoOffset> {
    let n = i64::from(steps(tuned, baseline));
    let sign = i64::from((tuned - baseline).signum());
    let fine = i64::from(fine_step.max(1));
    let mut out: Vec<CoOffset> = Vec::new();
    for (num, den) in [(3, 4), (1, 2), (1, 4)] {
        let k = n * num / den / fine * fine;
        if k == 0 || k >= n {
            continue;
        }
        let Ok(offset) = CoOffset::try_from(i64::from(baseline) + sign * k) else {
            continue;
        };
        if !out.contains(&offset) {
            out.push(offset);
        }
    }
    out
}

/// What a finished clock check decided.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Decision {
    /// A shallower offset is more than [`FASTER_SHARE`] faster than the tuned one: the core
    /// slows its own clock at the tuned offset. `recommended` is the least aggressive measured
    /// offset within [`EQUAL_SHARE`] of the best score; `fastest` the best-scoring point.
    Stretching {
        recommended: CoOffset,
        fastest: ClockPoint,
    },
    /// No shallower offset is faster: the value stays.
    Keep,
}

/// Decide on score (work done): `tuned_score` is the tuned benchmark's own single-core score
/// at `tuned`; `points` the clock check's measurements (the re-run at `tuned` among them).
pub(crate) fn decide(
    baseline: CoOffset,
    tuned: CoOffset,
    tuned_score: f64,
    points: &[ClockPoint],
) -> Decision {
    let at_tuned = points
        .iter()
        .filter(|p| p.offset == tuned)
        .map(|p| p.score)
        .fold(tuned_score, f64::max);
    let Some(fastest) = points
        .iter()
        .filter(|p| p.offset != tuned)
        .max_by(|a, b| a.score.total_cmp(&b.score))
        .copied()
    else {
        return Decision::Keep;
    };
    if fastest.score <= at_tuned * (1.0 + FASTER_SHARE) {
        return Decision::Keep;
    }
    let floor = fastest.score * (1.0 - EQUAL_SHARE);
    let recommended = points
        .iter()
        .filter(|p| p.score >= floor)
        .min_by_key(|p| steps(p.offset, baseline))
        .map_or(fastest.offset, |p| p.offset);
    Decision::Stretching {
        recommended,
        fastest,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use zc_core::BenchResult;

    fn result(score: f64, mhz: f64) -> BenchResult {
        BenchResult {
            score,
            effective_mhz: Some(mhz as f32),
            package_w: None,
            max_temp_c: None,
        }
    }

    /// The owner's 7700X, session 1: (core, tuned offset, stock MHz, tuned MHz), baselines 0.
    const EVIDENCE: [(u16, CoOffset, f64, f64); 8] = [
        (0, -23, 5548.9146, 5698.574),
        (1, -31, 5551.931, 5730.679),
        (2, -30, 5524.9575, 5713.216),
        (3, -23, 5507.535, 5667.5977),
        (4, -28, 5499.664, 5689.869),
        (5, -27, 5511.956, 5687.9033),
        (6, -3, 5499.7607, 5524.961),
        (7, -30, 5501.787, 5547.964),
    ];

    fn summaries(rows: &[(u16, CoOffset, f64, f64)]) -> (BenchSummary, BenchSummary) {
        let pick = |mhz: fn(&(u16, CoOffset, f64, f64)) -> f64| BenchSummary {
            all_core: None,
            single_core: rows
                .iter()
                .map(|row| (CoreId(row.0), result(1.0, mhz(row))))
                .collect(),
        };
        (pick(|row| row.2), pick(|row| row.3))
    }

    fn analyze_rows(rows: &[(u16, CoOffset, f64, f64)]) -> BTreeMap<CoreId, CorePerf> {
        let (stock, tuned) = summaries(rows);
        let offsets = rows.iter().map(|row| (CoreId(row.0), row.1)).collect();
        let baselines = rows.iter().map(|row| (CoreId(row.0), 0)).collect();
        analyze(&stock, &tuned, &offsets, &baselines)
    }

    /// The real session: core 7 alone is suspect, at about 6.5 MHz per count of its peers;
    /// core 6 (3 counts deep) expects too little to judge.
    #[test]
    fn the_real_evidence_flags_core_7_only() {
        let perf = analyze_rows(&EVIDENCE);
        let suspects: Vec<u16> = perf
            .iter()
            .filter(|(_, p)| p.suspect)
            .map(|(c, _)| c.0)
            .collect();
        assert_eq!(suspects, [7]);
        let core7 = &perf[&CoreId(7)];
        let rate = f64::from(core7.expected_mhz.unwrap()) / 30.0;
        assert!((rate - 6.52).abs() < 0.01, "rate {rate}");
        assert!((core7.gain_mhz - 46.18).abs() < 0.01, "{}", core7.gain_mhz);
        assert_eq!(core7.offset, -30);
        let core6 = &perf[&CoreId(6)];
        assert!(core6.expected_mhz.unwrap() < 60.0 && !core6.suspect);
    }

    /// Fewer than two other cores 10 or more counts deep: no rate, not suspect.
    #[test]
    fn fewer_than_two_peers_give_no_rate() {
        // Core 1 gains nothing at -30, but its only deep peer is core 0 (core 2 is 5 deep).
        let rows = [
            (0, -30, 5500.0, 5700.0),
            (1, -30, 5500.0, 5500.0),
            (2, -5, 5500.0, 5530.0),
        ];
        let perf = analyze_rows(&rows);
        for core in [0, 1] {
            let p = &perf[&CoreId(core)];
            assert!(p.expected_mhz.is_none() && !p.suspect, "core {core}: {p:?}");
        }
        // A third deep core gives a rate: core 1 is suspect.
        let rows = [
            (0, -30, 5500.0, 5700.0),
            (1, -30, 5500.0, 5500.0),
            (2, -20, 5500.0, 5630.0),
        ];
        assert!(analyze_rows(&rows)[&CoreId(1)].suspect);
    }

    /// 3/4, 1/2 and 1/4 of the way, rounded to the fine step toward the baseline: never the
    /// baseline or the tuned offset, never twice, on the fine-step grid, deepest first.
    #[test]
    fn shallower_offsets_lie_strictly_between_on_the_grid() {
        for (baseline, tuned, fine, want) in [
            (0, -30, 1, vec![-22, -15, -7]),
            (-10, -40, 1, vec![-32, -25, -17]),
            (0, 20, 1, vec![15, 10, 5]),
            (0, -30, 2, vec![-22, -14, -6]),
            (0, -4, 2, vec![-2]),
            (0, -3, 1, vec![-2, -1]),
            (0, -1, 1, vec![]),
        ] {
            assert_eq!(
                shallower_offsets(baseline, tuned, fine),
                want,
                "{baseline}..{tuned}/{fine}"
            );
        }
        for baseline in [-10, 0, 5] {
            for depth in 1..=60 {
                for fine in 1..=3 {
                    for dir in [-1, 1] {
                        let tuned = baseline + dir * depth;
                        let got = shallower_offsets(baseline, tuned, fine);
                        let mut seen = got.clone();
                        seen.sort_unstable();
                        seen.dedup();
                        assert_eq!(seen.len(), got.len(), "duplicate in {got:?}");
                        for o in got {
                            let k = steps(o, baseline);
                            assert!(
                                k > 0 && k < steps(tuned, baseline),
                                "{o} in {baseline}..{tuned}"
                            );
                            assert_eq!((o - baseline).signum(), dir);
                            assert_eq!(k % fine.unsigned_abs(), 0, "{o} off the grid");
                        }
                    }
                }
            }
        }
    }

    /// The decision on score: more than 1 % faster at a shallower offset recommends the least
    /// aggressive offset within 0.5 % of the best; otherwise the value stays.
    #[test]
    fn the_clock_check_decides_on_score() {
        let p = |offset, score| ClockPoint {
            offset,
            score,
            effective_mhz: None,
        };
        let stretch = Decision::Stretching {
            recommended: -15,
            fastest: p(-15, 451_000.0),
        };
        for (name, tuned_score, points, want) in [
            (
                "a one-off: the re-run is normal and nothing shallower is faster",
                439_846.0,
                vec![
                    p(-30, 452_000.0),
                    p(-22, 451_000.0),
                    p(-15, 450_000.0),
                    p(-7, 446_000.0),
                ],
                Decision::Keep,
            ),
            (
                "stretching: -15 is fastest, -7 is 0.8 % slower",
                439_846.0,
                vec![
                    p(-30, 440_100.0),
                    p(-22, 447_000.0),
                    p(-15, 451_000.0),
                    p(-7, 447_400.0),
                ],
                stretch,
            ),
            (
                "stretching: -7 is within 0.5 % of the best and the least aggressive",
                439_846.0,
                vec![
                    p(-30, 440_100.0),
                    p(-22, 447_000.0),
                    p(-15, 451_000.0),
                    p(-7, 449_000.0),
                ],
                Decision::Stretching {
                    recommended: -7,
                    fastest: p(-15, 451_000.0),
                },
            ),
            (
                "exactly 1 % faster is not faster",
                440_000.0,
                vec![p(-30, 439_000.0), p(-15, 444_400.0)],
                Decision::Keep,
            ),
            (
                "the higher of the two tuned scores counts",
                430_000.0,
                vec![p(-30, 446_000.0), p(-15, 450_000.0)],
                Decision::Keep,
            ),
            (
                "no shallower offset measured",
                430_000.0,
                vec![p(-30, 431_000.0)],
                Decision::Keep,
            ),
        ] {
            assert_eq!(decide(0, -30, tuned_score, &points), want, "{name}");
        }
    }
}
