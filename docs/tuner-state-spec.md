# Tuner core state machine: transition specification

Ported from linux-corecycler `docs/tuner-state-spec.md` (GPL-3.0-or-later) and updated for
zencurve's tuner (`crates/zc-tuner`).

The per-core state machine's allowed transition relation, declared as data and executed
exhaustively by `crates/zc-tuner/src/tests/transition_spec.rs`: every (phase x outcome x
offset scenario) combination is driven through the real `Rules::advance` /
`Rules::apply_crash_penalty`, and any transition outside this chart fails the suite. Safety
invariants are asserted after every single transition. Which core is tested next is
upstream's `docs/test-order-spec.md`; this chart covers what happens to a core once it has a
verdict. Phases are named as the API serializes them.

## Verdict transitions (`Rules::advance`)

| Phase | PASS -> | FAIL -> |
|---|---|---|
| not_started | coarse_search (entry step, verdict ignored) | coarse_search |
| coarse_search | coarse_search, settled (hit the offset limit) | fine_search, settled |
| fine_search | fine_search, settled | settled |
| settled | confirming, confirmed (no best found) | same |
| confirming | confirmed (hardening_t1 with tiers) | confirming (retry), failed_confirm |
| failed_confirm | backoff_preconfirm, confirmed (at baseline) | same |
| backoff_preconfirm | backoff_preconfirm (midpoint probe), backoff_confirming, confirmed (converged; hardening_t1 with tiers) | backoff_preconfirm, confirmed (floor/baseline) |
| backoff_confirming | confirmed, backoff_preconfirm (midpoint; hardening_t1 with tiers) | backoff_preconfirm, confirmed |
| hardening_t1 | hardening_t1 (tier probe), hardening_t2 (next tier), hardened (last tier) | hardening_t1 (tier probe), hardening_t2 (tier done at its pass), hardened (at baseline, or last tier done) |
| hardening_t2 | hardening_t2 (tier probe), hardening_t1 (next tier), hardened | hardening_t2 (tier probe), hardening_t1 (tier done at its pass), hardened |
| confirmed | confirmed (absorbing) | confirmed |
| hardened | hardened (absorbing) | hardened |
| excluded | not in the search: the owner holds it at its baseline; no verdict moves it | same |

`hardening_t1` / `hardening_t2` alternate from tier to tier; `hardening_tier_index` numbers
the tier.

## Hardening tier search (`Rules::advance_tier`)

Upstream walks a failing tier back one fine step per test from the search's value. On real
hardware a tier with a much harsher load than the search failed a dozen steps in a row that
way (300 s per test), and the apparatus breaker read the streak as a broken test setup.
zencurve searches within the tier instead. Each core keeps two tier-local bounds,
persisted and cleared whenever the core moves to the next tier or leaves hardening:
`tier_fail_bound` (the least aggressive offset that failed this tier) and `tier_pass_bound`
(the most aggressive offset that passed it). For a verdict at the current offset X:

- **Fail:** X becomes the fail bound. Without a pass bound the next probe is X backed off by
  `coarse_step` toward the baseline; when that is at or past the baseline the core settles
  at its baseline, hardened, with a warning that names the tier ("fails ... even near
  stock"). With a pass bound P the next probe is the midpoint of P and X (rounded toward P),
  or, when X and P are within `fine_step`, the tier is done at P.
- **Pass:** with a fail bound F more than `fine_step` away, X becomes the pass bound and the
  midpoint toward F is probed, still in the tier. Otherwise the tier is done at X.
- **Tier done at V:** current and best become V, the bounds are cleared, and the next tier
  starts at V (after the last tier the core is hardened at V).
- While probing, `best_offset` is the tier's pass bound, or the probe when the tier has no
  pass yet. A curve tier counts as one verdict per offset: every point passing is a pass,
  any failing point a fail, and the next verdict starts again at its first point.
- The tier search ends on its own, so its failures never count toward the apparatus
  breaker's streak. Its own sign of a broken test program: when a tier settles a core at
  its baseline although the core passed the search below it, and the same tier already did
  that to another such core in this session, the session pauses once for that tier
  (`tier_failed_near_stock`, persisted). Resuming accepts stock for the core; the owner can
  instead remove the tier in Settings for the next session.

## Hard-crash transitions (`Rules::apply_crash_penalty`)

Every search, confirm and terminal phase is forced into backoff_preconfirm (a crash
invalidates any confirmation); not_started, settled, failed_confirm and backoff_confirming
keep their phase while the offsets back off. After every crash penalty: `best_offset` is
set (never None), never more aggressive than the penalized current, the crashed value is a
hard fail bound, the penalty never overshoots stock (CO=0), and the tier search's bounds are
cleared. An excluded core is never penalized: evidence naming it is logged, not applied.

## Guards that make the function total

- **Contradictory evidence**: a PASS at or beyond a recorded fail bound must not widen the
  bounds (failures outrank passes). In the backoff search the pass is dropped and the search
  steps back to just inside the fail bound; in a hardening tier the pass counts as that
  failure, and a tier pass bound at or beyond a failure is dropped.
- **Normalization**: a persisted backoff-phase row without `best_offset` is normalized to
  the baseline instead of breaking the arithmetic.
- **Time budget**: `max_core_time_seconds` covers the search phases only. A core that used
  up its budget is settled confirmed at its best and then still hardens; hardening verdicts
  never settle it back (upstream did, and its completion check promoted the core into the
  first tier again, forever).
- **Persistence boundary**: a core state with offsets outside the sane CO range (the tier
  bounds included) or invalid counters is rejected at the boundary, in both directions.

## Invariants (asserted after every transition in the sweep)

1. Offsets never exceed `max_offset` in the aggressive direction.
2. `backoff_pass_bound` is never more aggressive than `backoff_fail_bound`.
3. Tier bounds exist only in a hardening phase; a tier pass bound exists only with a tier
   fail bound; the probe lies strictly between them (less aggressive than the fail bound,
   more aggressive than the pass bound).
4. Counters never go negative.
5. Every produced state passes the persistence-boundary sanity guard.

## Verdict classes that never enter this state machine

- `thermal`: cool down and retry the same offset (no transition), bounded.
- `startup`: environment fault: nothing ran, nothing is proven; the session pauses. A
  memory validation stage or a benchmark step that cannot run is skipped instead.
- `apparatus` and apparatus-breaker trips (implausible fail streaks, search flow only, never
  hardening tier failures): retry without a verdict, or roll back to the most aggressive
  proven pass, re-enter confirming (tier bounds cleared), pause.
- Benchmark steps: a failure at stock settings fails the stock check like a failed
  preflight (nobody is penalized). A failure at the tuned values is a validation failure of
  that core: its best becomes one fine step less aggressive than the value that failed
  (validation's back-off), then one final clean validation pass and the benchmark again.

## Crash attribution on resume (`Tuner::recover`)

Evidence outranks policy; a guess is never written. Machine checks of the crashed boot
logged before the crashed test started belong to earlier tests and are not evidence.
Priority order:

1. Kernel forensics: penalize exactly the cores the kernel's machine checks name, anchored
   at their resident values (a core at stock, or excluded, is named but not penalized).
2. A persisted hunt slot (`hunting_core`): the box died while one core was stressed alone
   with every other core at stock: proof by isolation.
3. A single in-test core in the search flow: direct blame.
4. The CO journal's un-survived residents (a stock check, run or taken over, proves every
   baseline survived).
5. Anything ambiguous (several cores in test, or any crash with all offsets live:
   validation, soak, tuned benchmark): penalize nobody; run the isolated crash hunt (per-core
   slots at the tuned value with every other core at stock, most suspect first). A slot
   failure convicts its core. After `max_unattributed_crash_hunts` fruitless hunts in a row
   the session pauses for the owner.

A crash at stock settings (preflight, stock benchmark) indicts the system, never an offset:
the stock check fails and nobody is penalized. That, and later a machine check naming a
core at offset 0 or at its baseline, refutes any stored stock check of the machine
(`Tuner::stock_refuted`). Machine checks on other cores during a live
test use `apply_crash_penalty` with one step and no crash count for corrected errors and
the full penalty for uncorrected ones, so the chart above holds.
