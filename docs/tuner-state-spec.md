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

## Full passes (not upstream)

A Prime95 test cycles through the FFT sizes of its preset, and y-cruncher through its
component tests. A fixed slot can end before the size that fails is reached: the owner's
core 7 failed Prime95 AVX2 large at 5600K at a value that had passed every test of its
session. So these tests run one full pass of their test set (`Coverage::FullPass`): at least
their duration, at most a cap. The runner stops a test at the first moment both hold: the
duration is over and every torture thread (every lane of a parallel test) has run its whole
list.

- **Which tests.** The confirmation of a searched value runs a full pass, capped by
  `confirm_pass_cap_seconds` (default 30 min). So does each sustained mprime or y-cruncher
  hardening tier, capped by `tier_pass_cap_seconds` (default 45 min); the minimum for both is
  `confirm_duration_seconds`. The coarse and fine search, the spectrum and curve tiers, the
  validation stages and the crash hunt stay timed. A cap of 0 makes that test timed again.
- **Default tiers, in order.** Prime95 AVX2 large (the load that failed core 7), SSE huge
  (CoreCycler's default, the highest single-core boost), SSE small, SSE large, y-cruncher,
  SSE small with varying load, SSE small curve.
- **Minutes per FFT size.** mprime runs every FFT size of a preset for `TortureTime`
  minutes before the next one. With its default (more than 5 minutes, measured), a
  300 s test never left the first size of its preset. zencurve uses 1 minute, so each size
  gets one test of 20 to 60 s on a 7700X. A tier's `torture_minutes` (1 to 60, default 1)
  stays longer on every size, and its cap grows by the same factor. A test request can
  also pin one size (`fft_pin_k`), which mprime then runs continuously.
- **Hitting the cap.** A pass that stopped at the cap is still a pass, but the test does not
  count as covered:
  1. it runs once more at the same offset with twice the cap (`pass_retry`, persisted);
  2. if it falls short again, the tier goes on as passed, and the core keeps a plain reason
     ("Prime95 AVX2 large could not finish one full pass in 90 min.",
     `coverage_short`).

  Such a core's value is provisional (`provisional`, `note`) even after the session
  completes. The reasons are dropped only when the core is confirmed again from scratch (a
  new confirmation, or validating again).
- **No report counts as none.** A workload with a pass notion (`Workload::has_full_pass`: a
  sustained or parallel mprime / y-cruncher test) that reports no coverage is treated like
  a test that hit the cap. A workload without one runs its duration.
- **Interrupted tests.** A full-pass test that was cancelled or interrupted (pause and
  power-off, a daemon restart) earns no pass, and its partial coverage counts for nothing.
  The same step runs again from the start, with the same cap; a retry keeps its doubled cap.
  Every finished tier and core stays done.
- **Measured pass times** (`pass_times`, persisted) feed the time estimates. Each one is the
  elapsed time of the latest single-core test of that spec that finished a full pass.

## Validating again (not upstream)

`Tuner::validate_again(current)` reopens a session that has a value for every core that is
not excluded: a completed session, or one stopped during validation, the benchmark or a
performance check. A quarantined session is refused, and so is a session where a core still
has no value.

- **What runs.** Every core that is not excluded starts the hardening tiers of `current`
  (the owner's settings now, with their full-pass caps) at its final value. Then a fresh
  validation pass runs from stage 1, then the tuned benchmark.
- **Failures** back the core off as in the first run, so a value only stays the same or
  becomes less aggressive.
- **Final values.** Values are provisional until that fresh pass is clean (I9).
- **Kept:** values, baselines (positive floors too), crash and machine-check evidence, the
  stock check and stock benchmark, the excluded cores.
- **Dropped:** completion, validation progress, the tuned benchmark and its performance
  check, pauses, waits, the outstanding test, and each core's full-pass shortfalls.

`validate_again_estimate(current)` and `remaining_estimate()` add up the time needed:
- each core's hardening tiers, at this machine's measured pass time where known, else a
  nominal one, kept between the tier's minimum and its cap;
- the rest of any search and confirmation;
- the validation stages not yet passed;
- the benchmark.

## Hard-crash transitions (`Rules::apply_crash_penalty`)

Every search, confirm and terminal phase is forced into backoff_preconfirm (a crash
invalidates any confirmation); not_started, settled, failed_confirm and backoff_confirming
keep their phase while the offsets back off.

After every crash penalty:
- `best_offset` is set (never None), and never more aggressive than the penalized current;
- the tier search's bounds are cleared;
- the crashed value is a hard fail bound, and the penalty never overshoots stock (CO=0).
  The exception is a crash at a stock floor, which raises the floor instead (see Positive
  offsets below; the search below the floor is then over, its bounds included).

An excluded core is never penalized: evidence naming it is logged, not applied.

## Positive offsets (not upstream)

A core that fails at its floor (its baseline) when that floor is 0 is not given up. This
applies when `allow_positive` is on (the default), or when the CPU runs a boost override
(`Tuner::set_boost_override`), and only when the search goes negative.

- **Raising the floor.** The floor rises one step: +2, +4, ... up to `max_positive_offset`
  (default +10). The core is tested there by the same tests that failed:
  - the hardening tier goes on at the new floor;
  - the backoff phases (and a failed confirmation) check and confirm it;
  - validation's back-off re-tests it alone;
  - a crash there is charged with it.

  The search below the floor is over, so its fail and pass bounds are cleared.
- **Result.** The core's result is the smallest positive value that passes, validation
  included.
- **Positive floors behave as baselines.** A positive floor is the core's baseline from then
  on: other cores' tests and idle time hold it there. A machine check at a positive floor is
  not "at stock", so it does not refute the stock check.
- **Upper limit.** A failure at `max_positive_offset` marks the core `positive_exhausted`.
  Today's failure follows: the core settles at that floor; its hardening ends; validation
  pauses when nothing is left to give. Results and the narrative say it is unstable even
  with that offset.
- **Display.** Results carry a plain `note` per core ("Needs more voltage than stock with
  your boost override."). Narrative and test labels show positive values with a "+".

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
  preflight (nobody is penalized). A failure at the tuned values, or at a clock-check
  step's offset, is a validation failure of that core: its best becomes one fine step less
  aggressive than the value that failed (validation's back-off), then one final clean
  validation pass and the benchmark again.

## Performance check after the tuned benchmark (not upstream)

A core whose voltage is too low for its clock can slow that clock itself (clock
stretching) and still pass every stability test. An absolute clock-stretch metric
(APERF/MPERF) cannot see this on a boosting CPU, so zencurve compares the cores with each
other instead. The constants are first values from one machine (the owner's 7700X).

- **Relative check** (once the tuned benchmark finishes and both benchmarks exist). It
  covers each core measured alone in both benchmarks, with a clock reading in both:
  - `steps` is the count between its tuned benchmark offset and its baseline;
  - `gain` is its effective MHz at tuned minus at stock;
  - `rate` is the median `gain/steps` of the other cores at least 10 steps from their
    baselines. There is no rate with fewer than 2 such cores.
  - `expected` is `rate x steps`.

  A core is suspect when `expected >= 60` MHz and `gain < 0.4 x expected`.
- **Clock check** of each suspect core, one after the other. Each step is a single-core
  benchmark of `bench_single_core_seconds`, with every other core idle at its tuned
  benchmark offset. The steps run at:
  1. the tuned offset again;
  2. 3/4, 1/2 and 1/4 of the way from the baseline to it, each rounded to the fine step
     toward the baseline. These are never the baseline or the tuned offset, and no offset
     is measured twice.
- **Decision on score.** `tuned` is the higher of the two scores at the tuned offset.
  - If a shallower offset scores more than 1 % above `tuned`, the recommended BIOS value is
    the least aggressive measured offset within 0.5 % of the best score.
  - Otherwise nothing changes. A re-run that gains normally was a one-off.

  The validated profile is never changed by this decision.
- **Failures and crashes:**
  - A failure in a clock-check step is handled as in the tuned benchmark.
  - A crash in a step blames that core at the step's offset (rule 3 below).
  - A step that cannot run, or measures nothing, ends the check; unchecked cores get no
    recommendation.
  - Thermal and apparatus stops repeat the step, bounded.
- **Resume:** the check is persisted (`bench.check`, `bench.perf`). An interrupted check
  continues at its step while the validated profile is unchanged.
- **Re-check** (`Tuner::check_performance`): runs the tuned benchmark and the clock check
  again on a completed session whose values are validated, with the benchmark on and a
  stock benchmark present. Their earlier results are replaced, and the session completes
  again. Any back-off on the way (failure, crash, hardware evidence) makes the values
  provisional and re-opens validation.
  - Stopping the check while nothing moved (`Tuner::cancel_performance_check`) completes the
    session again with the results it had before. These are kept aside in
    `bench.recheck` while the check runs.
  - After a back-off, the session stops like any other.

## Crash attribution on resume (`Tuner::recover`)

Evidence outranks policy; a guess is never written. Machine checks of the crashed boot
logged before the crashed test started belong to earlier tests and are not evidence.
Priority order:

1. Kernel forensics: penalize exactly the cores the kernel's machine checks name, anchored
   at their resident values (a core at stock, or excluded, is named but not penalized).
2. A persisted hunt slot (`hunting_core`): the box died while one core was stressed alone
   with every other core at stock: proof by isolation.
3. A single in-test core in the search flow, or in a clock-check step (blamed at the step's
   offset): direct blame.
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
