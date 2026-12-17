//! Positive offsets for a core that fails at 0 (not upstream).

use super::*;

/// Cores 0 and 1 of four, one hardening tier (or none), three validation stages, no
/// preflight or benchmark; `boost`: the CPU's boost override.
fn session(tiers: bool, allow_positive: bool, boost: Option<i32>) -> Tuner {
    let mut t = tuner(
        &topo_single_ccd(),
        cfg_with(|cfg| {
            cfg.cores_to_test = Some(vec![CoreId(0), CoreId(1)]);
            cfg.hardening_tiers.truncate(usize::from(tiers));
            cfg.validate_transitions = false;
            cfg.validate_spectrum = false;
            cfg.validate_memory = false;
            cfg.validate_soak = false;
            cfg.allow_positive = allow_positive;
        }),
    );
    t.set_boost_override(boost);
    t
}

/// Run the session to its end on a machine where core 0 passes down to -20 and core 1 only
/// at `need` or above. Returns the offsets core 1 was tested at from 0 up (each once, in
/// order), how the session ended, and its narrative.
fn drive(t: &mut Tuner, need: CoOffset) -> (Vec<CoOffset>, Command, Vec<Narrative>) {
    let needs = |core: CoreId| if core == c(1) { need } else { -20 };
    let (mut offsets, mut story) = (Vec::new(), Vec::new());
    for _ in 0..2000 {
        match t.next() {
            Command::Run(req) => {
                if req.stressed.contains(&c(1))
                    && let Some(&o) = req.co.get(&c(1))
                    && o >= 0
                    && !offsets.contains(&o)
                {
                    offsets.push(o);
                }
                let failing = req
                    .stressed
                    .iter()
                    .copied()
                    .find(|&k| req.co.get(&k).is_some_and(|&o| o < needs(k)));
                let r = failing.map_or_else(|| pass(req.id), |k| fail(req.id, k));
                story.extend(t.record(&r).narrative);
            }
            Command::Wait { .. } => {}
            end => {
                story.extend(t.take_narrative());
                return (offsets, end, story);
            }
        }
    }
    panic!("the session did not end");
}

/// A core that fails at 0 (in a hardening tier, or in validation) is tried at +2, +4, ...
/// with the same tests, and its result is the smallest positive value that passes, shown
/// with its sign and a plain reason. A boost override allows it with positive offsets off.
#[test]
fn a_core_that_fails_at_stock_gets_the_smallest_positive_value_that_passes() {
    let more = "Needs more voltage than stock: unstable at 0.";
    let boost = "Needs more voltage than stock with your boost override.";
    // (case, tiers, allow_positive, boost override, need, tested from 0 up, result, note)
    let cases: [(
        &str,
        bool,
        bool,
        Option<i32>,
        CoOffset,
        &[CoOffset],
        CoOffset,
        &str,
    ); 3] = [
        (
            "a hardening tier fails at 0",
            true,
            true,
            None,
            4,
            &[0, 2, 4],
            4,
            more,
        ),
        (
            "validation fails at 0",
            false,
            true,
            None,
            2,
            &[0, 2],
            2,
            more,
        ),
        (
            "the boost override needs it",
            true,
            false,
            Some(200),
            2,
            &[0, 2],
            2,
            boost,
        ),
    ];
    for (name, tiers, allow, mhz, need, tested, value, note) in cases {
        let mut t = session(tiers, allow, mhz);
        let (offsets, end, story) = drive(&mut t, need);
        assert!(matches!(end, Command::Complete { .. }), "{name}: {end:?}");
        assert_eq!(offsets, tested, "{name}");
        let summary = t.snapshot().results();
        let core1 = &summary.cores[1];
        assert_eq!(
            (core1.best, core1.provisional, core1.note.as_deref()),
            (Some(value), false, Some(note)),
            "{name}"
        );
        assert_eq!(summary.cores[0].note, None, "{name}");
        let shown = format!("+{value}");
        assert!(
            story
                .iter()
                .any(|n| n.message.starts_with("Core 1 is unstable at 0 (stock)"))
                && story.iter().any(|n| n.message.contains(&shown)),
            "{name}: {story:#?}"
        );
    }
}

/// Positive offsets stop at `max_positive_offset` (+10): a core unstable even there is
/// reported so, once, and the session stops as for any core with nothing left to give.
/// With positive offsets off, a core that fails at 0 never gets more than stock.
#[test]
fn positive_offsets_stop_at_their_limit() {
    let mut t = session(true, true, None);
    let (offsets, end, story) = drive(&mut t, 12);
    assert_eq!(offsets, [0, 2, 4, 6, 8, 10]);
    assert!(matches!(end, Command::Paused { .. }), "{end:?}");
    assert_eq!(
        t.snapshot().results().cores[1].note.as_deref(),
        Some("Unstable even with +10, the most voltage positive offsets may give.")
    );
    let told = story
        .iter()
        .filter(|n| {
            n.message
                == "Core 1 is unstable even with +10, the most voltage positive offsets may give."
        })
        .count();
    assert_eq!(told, 1, "{story:#?}");

    let mut t = session(true, false, None);
    let (offsets, end, _) = drive(&mut t, 2);
    assert_eq!(offsets, [0]);
    assert!(matches!(end, Command::Paused { .. }), "{end:?}");
    assert_eq!(t.snapshot().results().cores[1].note, None);
}
