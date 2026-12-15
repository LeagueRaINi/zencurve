//! Temperature curves: a pure, clock-injected step the daemon calls once a second.

use std::time::{Duration, Instant};

/// One header's curve setting (api.md `curve`).
#[derive(Debug, Clone, PartialEq)]
pub struct CurveSpec {
    /// Sensor ids; the hottest readable one drives the curve.
    pub sources: Vec<String>,
    /// `(temp_c, duty_pct)`, temperatures strictly rising, duties not falling.
    pub points: Vec<(f32, f32)>,
    pub hysteresis_c: f32,
    pub ramp_pct_per_s: f32,
}

pub const DEFAULT_HYSTERESIS_C: f32 = 3.0;
pub const DEFAULT_RAMP_PCT_PER_S: f32 = 8.0;
/// All sources unreadable for this long: 100 %.
pub const FAILSAFE_AFTER: Duration = Duration::from_secs(10);
const FAILSAFE_PCT: f32 = 100.0;

/// Every problem with `spec` (empty = valid), each as `(field, message)`. `field` is the
/// place within the curve: a key (`hysteresis_c`), or a key and the 0-based index of the
/// entry (`points.1`, `sources.0`). `message` is a sentence for the owner that keeps the
/// offending numbers and names no key. `sensor_ids`: the sensors that exist.
pub fn validate_curve(spec: &CurveSpec, sensor_ids: &[&str]) -> Vec<(String, String)> {
    let mut errors = Vec::new();
    if !(1..=4).contains(&spec.sources.len()) {
        errors.push((
            "sources".to_owned(),
            format!("Choose 1 to 4 sensors, not {}.", spec.sources.len()),
        ));
    }
    for (i, s) in spec.sources.iter().enumerate() {
        if !sensor_ids.contains(&s.as_str()) {
            errors.push((format!("sources.{i}"), format!("There is no sensor {s:?}.")));
        }
        if spec
            .sources
            .get(..i)
            .is_some_and(|before| before.contains(s))
        {
            errors.push((
                format!("sources.{i}"),
                format!("The sensor {s:?} is listed twice."),
            ));
        }
    }
    if !(2..=8).contains(&spec.points.len()) {
        errors.push((
            "points".to_owned(),
            format!("A curve has 2 to 8 points, not {}.", spec.points.len()),
        ));
    }
    let mut prev: Option<(f32, f32)> = None;
    for (i, &(t, d)) in spec.points.iter().enumerate() {
        let mut error = |message: String| errors.push((format!("points.{i}"), message));
        if !(t.is_finite() && (0.0..=120.0).contains(&t)) {
            error(format!("The temperature ({t}) must be between 0 and 120."));
        }
        if !(d.is_finite() && (0.0..=100.0).contains(&d)) {
            error(format!("The duty ({d}) must be between 0 and 100."));
        }
        if let Some((pt, pd)) = prev {
            if t <= pt {
                error(format!(
                    "The temperature ({t}) must be higher than the previous point's ({pt})."
                ));
            }
            if d < pd {
                error(format!(
                    "The duty ({d}) must not be lower than the previous point's ({pd})."
                ));
            }
        }
        prev = Some((t, d));
    }
    if !(spec.hysteresis_c.is_finite() && (0.0..=10.0).contains(&spec.hysteresis_c)) {
        errors.push((
            "hysteresis_c".to_owned(),
            format!("Must be between 0 and 10, not {}.", spec.hysteresis_c),
        ));
    }
    if !(spec.ramp_pct_per_s.is_finite() && (1.0..=100.0).contains(&spec.ramp_pct_per_s)) {
        errors.push((
            "ramp_pct_per_s".to_owned(),
            format!("Must be between 1 and 100, not {}.", spec.ramp_pct_per_s),
        ));
    }
    errors
}

/// Per-header memory between steps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CurveState {
    /// Commanded duty after the ramp.
    duty: Option<f32>,
    /// Target held by the hysteresis.
    target: Option<f32>,
    /// Temperature at which the target last rose.
    anchor_c: Option<f32>,
    last_at: Option<Instant>,
    unreadable_since: Option<Instant>,
    failsafe: bool,
}

impl CurveState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ramps from the duty the header had when it was taken over.
    pub fn starting_at(duty_pct: u8) -> Self {
        Self {
            duty: Some(f32::from(duty_pct)),
            ..Self::default()
        }
    }
}

/// One step's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurveStep {
    /// What the curve asks for now, before the ramp.
    pub target_pct: u8,
    /// What to drive the header at (after the ramp).
    pub duty_pct: u8,
    pub failsafe: bool,
    /// `failsafe` differs from the previous step (log one line).
    pub failsafe_changed: bool,
}

/// Linear between points, flat outside them.
fn interpolate(points: &[(f32, f32)], t: f32) -> f32 {
    let (Some(&(t0, d0)), Some(&(tn, dn))) = (points.first(), points.last()) else {
        return FAILSAFE_PCT;
    };
    if t <= t0 {
        return d0;
    }
    if t >= tn {
        return dn;
    }
    points
        .windows(2)
        .find_map(|w| match w {
            [(ta, da), (tb, db)] if t <= *tb => Some(da + (db - da) * (t - ta) / (tb - ta)),
            _ => None,
        })
        .unwrap_or(dn)
}

fn to_pct(v: f32) -> u8 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = v.clamp(0.0, 100.0).round() as u8;
    pct
}

/// Advances `state` to `now`. `temps`: one entry per `spec.sources`, same order, `None` =
/// unreadable.
///
/// The hottest readable source is mapped through the points. The target rises at once and
/// falls only once the temperature is `hysteresis_c` below where it last rose. The duty
/// moves toward the target by at most `ramp_pct_per_s` per second. With every source
/// unreadable the last target is held, and after [`FAILSAFE_AFTER`] the header runs at
/// 100 % at once (no ramp) until a source reads again.
pub fn curve_step(
    spec: &CurveSpec,
    state: &mut CurveState,
    temps: &[Option<f32>],
    now: Instant,
) -> CurveStep {
    let dt = state.last_at.map_or(0.0, |last| {
        now.saturating_duration_since(last).as_secs_f32()
    });
    state.last_at = Some(now);
    let was_failsafe = state.failsafe;
    let hottest = temps
        .iter()
        .flatten()
        .copied()
        .filter(|t| t.is_finite())
        .reduce(f32::max);

    let target = match hottest {
        Some(t) => {
            state.unreadable_since = None;
            state.failsafe = false;
            let raw = interpolate(&spec.points, t);
            match (state.target, state.anchor_c) {
                (Some(held), Some(anchor)) if raw < held => {
                    if t <= anchor - spec.hysteresis_c {
                        state.target = Some(raw);
                    }
                }
                _ => {
                    state.target = Some(raw);
                    state.anchor_c = Some(t);
                }
            }
            state.target.unwrap_or(raw)
        }
        None => {
            let since = *state.unreadable_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= FAILSAFE_AFTER {
                state.failsafe = true;
            }
            if state.failsafe {
                FAILSAFE_PCT
            } else {
                state.target.unwrap_or(FAILSAFE_PCT)
            }
        }
    };

    let duty = match state.duty {
        Some(d) if !state.failsafe => {
            let max = spec.ramp_pct_per_s * dt;
            d + (target - d).clamp(-max, max)
        }
        Some(_) | None => target,
    };
    state.duty = Some(duty);
    CurveStep {
        target_pct: to_pct(target),
        duty_pct: to_pct(duty),
        failsafe: state.failsafe,
        failsafe_changed: state.failsafe != was_failsafe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> CurveSpec {
        CurveSpec {
            sources: vec!["cpu".into(), "nvme-0000-02-00-0-temp1".into()],
            points: vec![(40.0, 30.0), (60.0, 50.0), (80.0, 100.0)],
            hysteresis_c: 3.0,
            ramp_pct_per_s: 10.0,
        }
    }

    #[test]
    fn curve_steps() {
        // (seconds since start, temps, target, duty, failsafe, failsafe_changed)
        type Row = (u64, [Option<f32>; 2], u8, u8, bool, bool, &'static str);
        let rows: &[Row] = &[
            (
                0,
                [Some(30.0), Some(20.0)],
                30,
                30,
                false,
                false,
                "flat below, first step jumps",
            ),
            (
                1,
                [Some(50.0), None],
                40,
                40,
                false,
                false,
                "interpolates; one source unreadable",
            ),
            (
                2,
                [Some(50.0), Some(72.0)],
                80,
                50,
                false,
                false,
                "hottest source; ramp +10/s",
            ),
            (
                3,
                [Some(70.0), None],
                80,
                60,
                false,
                false,
                "1 °C below the rise: held",
            ),
            (
                4,
                [Some(68.0), None],
                70,
                70,
                false,
                false,
                "3 °C below: falls",
            ),
            (
                5,
                [Some(70.0), None],
                75,
                75,
                false,
                false,
                "rises again at once",
            ),
            (
                6,
                [None, None],
                75,
                75,
                false,
                false,
                "unreadable: target held",
            ),
            (
                15,
                [None, None],
                75,
                75,
                false,
                false,
                "9 s unreadable: still held",
            ),
            (
                16,
                [None, None],
                100,
                100,
                true,
                true,
                "10 s: failsafe at once, no ramp",
            ),
            (17, [None, None], 100, 100, true, false, "stays in failsafe"),
            (
                18,
                [Some(30.0), None],
                30,
                90,
                false,
                true,
                "a source reads: curve, ramping down",
            ),
            (19, [Some(95.0), None], 100, 100, false, false, "flat above"),
            (
                20,
                [Some(10.0), Some(10.0)],
                30,
                90,
                false,
                false,
                "falls far below: ramp limits",
            ),
        ];
        let start = Instant::now();
        let mut state = CurveState::new();
        for &(at, temps, target, duty, failsafe, changed, what) in rows {
            let got = curve_step(&spec(), &mut state, &temps, start + Duration::from_secs(at));
            assert_eq!(
                (
                    got.target_pct,
                    got.duty_pct,
                    got.failsafe,
                    got.failsafe_changed
                ),
                (target, duty, failsafe, changed),
                "t={at}: {what}"
            );
        }
    }

    #[test]
    fn take_over_ramps_from_the_current_duty() {
        let mut state = CurveState::starting_at(20);
        let got = curve_step(&spec(), &mut state, &[Some(80.0), None], Instant::now());
        assert_eq!(
            (got.target_pct, got.duty_pct),
            (100, 20),
            "no time has passed yet"
        );
    }

    #[test]
    fn validation_reports_every_error() {
        let bad = CurveSpec {
            sources: vec!["cpu".into(), "cpu".into(), "gone".into()],
            points: vec![(50.0, 60.0), (40.0, 50.0), (130.0, 101.0)],
            hysteresis_c: 11.0,
            ramp_pct_per_s: 0.0,
        };
        let errors = validate_curve(&bad, &["cpu"]);
        let fields: Vec<&str> = errors.iter().map(|(field, _)| field.as_str()).collect();
        assert_eq!(
            fields,
            [
                "sources.1",
                "sources.2",
                "points.1",
                "points.1",
                "points.2",
                "points.2",
                "hysteresis_c",
                "ramp_pct_per_s"
            ],
            "{errors:#?}"
        );
        // The message is shown at the field: a sentence with the numbers, without the key.
        assert!(
            errors.contains(&(
                "points.1".into(),
                "The temperature (40) must be higher than the previous point's (50).".into()
            )),
            "{errors:#?}"
        );
        assert!(
            errors
                .iter()
                .all(|(_, m)| m.ends_with('.') && !m.contains('[') && !m.contains('_')),
            "{errors:#?}"
        );
        assert!(validate_curve(&spec(), &["cpu", "nvme-0000-02-00-0-temp1"]).is_empty());
    }
}
