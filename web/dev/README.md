# Web UI dev mock

`mock_server.py` serves `web/` and fakes every endpoint of `docs/api.md` (the event stream
included) against a simulated tuning session, so the UI can be developed and checked
without hardware or the daemon. Pairing, request signatures, counters, the clock window
and device management are verified for real, with the contract's derivations. Dev only:
nothing in `web/dev/` is shipped or embedded.

Python 3.8+ standard library only, no install step.

```sh
python web/dev/mock_server.py                  # http://127.0.0.1:8090/
python web/dev/mock_server.py --host 0.0.0.0   # reachable from a phone on the LAN
```

At start, and whenever the console code changes (when used, every 5 minutes, at every
simulated daemon start), the mock prints what the real machine shows on its own screen:

```
console pairing code: K7QF-2M5X-PD4T-HW3A-Z6BN   http://127.0.0.1:8090/#pair=K7QF2M5XPD4THW3AZ6BN
```

Open that link to pair, or open the page and type the code. `http://127.0.0.1:8090/dev/tty`
stands in for the machine's own screen: it shows the current console code as a QR and as
text, the way the real tuner's monitor does, so the scan flow can be tried with a phone on
the same network (start the mock with `--host 0.0.0.0` for that). It exists only in the
mock. `GET /dev/console` returns the
current code and link as JSON. Like the daemon, the mock answers 421 to a `Host` that is
not an IP literal, `zencurve` or `zencurve.local`: use `127.0.0.1`, not `localhost`.

## Checking the crypto

`check_vectors.mjs` runs `web/crypto.js` (SHA-256, HMAC-SHA256, pairing derivation,
request signing, code wrapping) against known answers and every row of the test vector
table in `docs/api.md`, then the client rules of `web/auth.js` against scripted answers:
one request may meet `stale_counter` and `stale_time` in either order, each is retried
once on that request, never twice; a forged `last_counter` is not followed; an `unpaired`
answer never deletes the stored key, and one about an older key leaves a newer pairing
alone. With `--mock` the same rules also run against a running mock, which is told through
`/dev/stale` what to answer:

```sh
bun web/dev/check_vectors.mjs      # or: node web/dev/check_vectors.mjs
bun web/dev/check_vectors.mjs --mock http://127.0.0.1:8090
```

## Checking the stylesheet

`check_style.mjs` proves that `web/style.css` uses nothing beside its three scales: every
padding, margin and gap is a step of the spacing scale (4 / 8 / 12 / 16 / 20 / 24 / 32),
every font size a step of the type scale, every radius one of 6 / 8 / 10 / 14 (or 50 % for
a circle):

```sh
bun web/dev/check_style.mjs
```

## Measuring the QR scan

`scan_bench_photos.py` (Pillow, numpy) turns the boot-test screenshots of tty1 into ten phone
photos of the console (12 and 24 MP, perspective, moire, glare, dim, codes from 4.6 % to
42 % of the frame width, one portrait photo with EXIF orientation) in `target/scan-bench/`.
`scan_bench.mjs` (Node, Playwright) times `web/scan.js` on them stage by stage in WebKit
and Chromium with the CPU throttled 4x, under the daemon's CSP; `--impl scan_before.js
--before <rev>` measures the version of another commit, `--no-wasm` the jsQR fallback:

```sh
python web/dev/scan_bench_photos.py
node web/dev/scan_bench.mjs --runs 3 --pw <dir with node_modules/playwright>   # options: head of the file
```

## What it simulates

Labels, log lines and reasons are the real daemon's wording (taken from a `--simulate`
run and from `crates/zc-tuner/src/engine.rs`): labels are headings (`Core 2: fine search at
-22`, `Validation stage 4: load/idle transitions, all cores`), log lines and reasons are
sentences (`Testing core 2: fine search at -22.`, `Paused by the owner.`). Validation answers of
`PUT /api/config` and `PUT /api/fans` have the contract's shape (`errors: [{ field,
message }]`, `[{ header, field, message }]` with `curve.points.<i>` and `curve.sources.<i>`
for one entry).

From boot: `starting`, then `fetching_tools` (mprime and y-cruncher download with progress;
y-cruncher fails its checksum once and retries), then `idle`. **Start** runs a session:

1. **Stock check**, once per machine: the preflight at stock offsets (all-core memory, then
   all-core CPU stress) and the stock benchmark (`workload.kind` `bench`: every core at
   once, then each alone). The mock starts with one on record (`machine.stock_check`), so a
   session skips it and takes over its benchmark; `DELETE /api/machine/stock-check`,
   `--no-stock-check` or the `preflight` jump make it run.
2. **Search**, core by core: coarse and fine search, a thermal stop with a cooldown
   (`waiting`) on the first core, a system crash on the second core (the API goes dark for
   `--downtime` seconds like a reboot, then the daemon comes back `starting` with a new
   clock epoch and attributes the crash), a failed confirm with back-off on the third
   core, hardening tiers including a frequency-capped **curve** tier
   (`test.freq_cap_mhz` set).
3. **Validation** stages 1-7; stage 2 fails without attribution once, a **crash hunt**
   finds the core, backs it off and validation restarts (`validation_dirty`).
4. **Tuned benchmark** at each validated offset less `bench_margin_steps` (config
   `benchmark` off: none, and `session.bench` stays empty), then the **performance check**:
   every core's single-core clock gain is compared with what the others gained per count
   (`perf` per core in `/api/results`). With 8 cores the session reproduces the numbers of
   a measured run: tuned offsets −23/−31/−30/−23/−28/−27/−3/−30, and core 7 gains 46 MHz at
   −30 where about 195 MHz is expected. It is the mock's one core that slows its own clock
   at deep offsets (the last core at any `--cores`), so a **clock check** follows: core 7
   alone at −30 again, then −22, −15 and −7 (`test.label` `Clock check: …`,
   `workload.kind` `bench`). It is fastest at −15, which becomes its `recommended_bios`.
5. **Complete**: results are final (`provisional: false`). With `auto_validate` off the
   session finishes after the search without validation: `complete` state, every core
   still `provisional`, `/api/results` `complete: false`, the reason in `session.reason`.

**Run a test** ([docs/api.md](../../docs/api.md#test-runs-post-apicheck-delete-apicheck-get-apichecks)): `POST /api/check`, `DELETE /api/check` and
`GET /api/checks` run a load the owner chose at offsets he chose, with a completed session or
none (`daemon.state` `checking`, the newest run in `status.check`, each step a `test`). One
passed run is on record at start. Each core has a hidden limit under bursty load
(zc-torture) a few counts shallower than under sustained load: at the limit or one count
deeper the step fails, two or more counts deeper the machine resets (the API goes dark for
`--downtime` seconds, then the run is recorded `crashed`). With the sheet values, zencurve
bursts on each core fail core 3 and crash on core 6; Prime95 passes. A reboot or power off
stops a running test first. `{"preset": "recheck"}` (optional `co`) rechecks the session's
sheet values: every core alone under zencurve's load (`presets.recheck` minutes in
`GET /api/checks`), then the best-rated pair and all together when no core failed alone (a
core without a result does not block them), else a Prime95 control on each core that failed; every
step carries `role`, `minutes` and `workload`.

Validation stage 6 (memory) fails once with the error named on core 0: that row of
`/api/sessions/{id}` has `blamed: 0` and `per_core` `{"0": "fail"}` (the other cores' loads
were stopped, so they are not judged); core 0 backs off one count and validation runs again.
Stage 2's first failure is charged to nobody (`blamed: null`, `per_core` naming core 5),
which starts the crash hunt.

Everything signed behaves as `docs/api.md` describes, error codes included: session
start/pause/resume/stop, `check-performance` on a completed session (the tuned benchmark
and the clock check run again; 409 with a sentence otherwise), core exclude/include/retest (the plan is rebuilt, results become
provisional again), `poweroff_when_done` with its grace countdown (`--grace`), reboot and
power off (the API goes dark and comes back; with `--simulate-flag` only the log line),
config PUT with `TunerConfig::validate()` (`errors: [{ field, message }]`), devices (rename, revoke, add-device codes with
their 5 minute life, at most 4 pending, 16 devices), key expiry. `/api/pair` has no attempt
limit, as in the contract.

**Fans:** a simulated nct6799 with four headers: `CPU fan` (BIOS), `Pump` (curve on two
sensors), one fixed header and one that is not controllable. Curves, ramp limit, failsafe,
identify (8 s) and the stall detection work; PUT validates like the contract and answers
400 with `errors`. **Machines:** two profiles with sessions (another PC as history, and
this one); `POST /api/machine` answers the undecided question. **Diagnostics:**
`GET /api/diagnostics` (signed) answers `text/plain` after `--diag-seconds`, 503 with
`Retry-After` while another run is in progress.

**Telemetry history:** `GET /api/telemetry` starts with 25 hours of 5 s rows before the
mock started: a quiet night, a tuning session, a crash on core 3 about 3 h 10 min ago (the
machine dark for 2.5 min, a new `boot_id`, and the recovery lines backdated at the start of
the event log), then the session again. From the start on it keeps a 1 s row per live
sample (a simulated crash makes a new boot there too) and downsamples to `points` like the
daemon (averages, the Tctl maximum of maxima, never two boots in one row).

## Options

| Option | Default | Meaning |
|---|---|---|
| `--host`, `--port` | `127.0.0.1`, `8090` | Bind address (exclusive: a busy port fails instead of being shared; 8080 is refused) |
| `--cores N` | 8 | Core count (6, 8, 12, 16 and 96 get a matching CPU model) |
| `--speed X` | 20 | Simulated seconds per real second (test durations shrink accordingly) |
| `--seed N` | 7 | Hidden per-core limits |
| `--downtime S` | 6 | Seconds the API stays dark after a simulated crash or reboot (power off: 2.5 times that) |
| `--pair-code CODE` | random | First console pairing code |
| `--grace S` | 60 | Countdown before a completed session powers off |
| `--preflight-fail` | off | The first preflight fails: paused with a "fix RAM/EXPO first" reason |
| `--null-sensors` | off | Package power and Vcore are `null` |
| `--supervisor` | off | Report an ESP32 supervisor with a last action |
| `--supervisor-lost` | off | Report `supervisor.lost` |
| `--simulate-flag` | off | Report `daemon.simulate: true`; power actions only write their log line |
| `--fans-access` | off | The firmware reserves the fan controller: `/api/fans` is unavailable with `access.needed` until access is allowed and the mock rebooted |
| `--efi-readonly` | off | `POST /api/fans/access` answers 412 |
| `--undecided` | off | Start with `machine.undecided` (same board and CPU model, other per-core ratings) |
| `--no-stock-check` | off | This machine has no stock check on record: the first session runs it |
| `--no-firmware-setup` | off | Report `firmware_setup: false`: "Restart into BIOS" is disabled with its reason and the action answers 409 |
| `--no-core-rating` | off | Every core's `rating` and `rank` are `null`: no ranks on the lanes or in the core sheet |
| `--positive-core N` | none | Core N is unstable at 0 and needs +4: the search gives it more voltage than stock, with the core's `note` |
| `--curve-shaper V` | works | What the CPU does with the Curve Shaper (`works`, `no_effect`, `unclear`, `unmeasurable`; `refused`: the SMU refuses every write, so the check's +10 step is `not_run`, the run passes with the refusal as its reason and the verdict is `refused` without volts), or `unsupported` |
| `--exchange S` | present | The ZENCURVE drive: `present` (written at start and after each run), `missing`, or `error` (its last use failed) |
| `--diag-seconds S` | 2.5 | How long `GET /api/diagnostics` takes |
| `--no-telemetry-file` | off | `GET /api/telemetry` answers `persistent: false` and only the last 60 minutes, as a daemon that cannot write `telemetry.db` |
| `--chaos P` | 0 | Replace each field of status, log, results, system and session JSON with `null` or a wrong type with probability P; the UI must keep rendering without errors |
| `--verbose` | off | Log every request |

## Dev endpoints

Mock only, unsigned. All answer JSON.

`POST /dev/jump?to=<target>` resets the simulation and fast-forwards to a state. Its sessions reproduce the owner's
session 1, stored at the safety margin 2 it ran with; a session started from the UI uses the saved config (margin 3 by
default). Test runs hold every session's values as the tuner does: a stability failure of a stress load charged to one
core alone (it alone loaded) caps that core's value one count short of the failure, with a `note` saying so; a failure
no single core is charged with (several cores loaded together) makes the values they ran at `contradicted`, not final.

| Target | State |
|---|---|
| `boot` | Fresh boot: starting, then tool download |
| `fetching_tools` | Tools downloading |
| `no_network` | No network yet: the tools are `waiting_for_network`, nothing fails |
| `idle` | Tools verified, no session |
| `preflight` | New session, the stock check runs (it is forgotten first): preflight test running |
| `bench_stock` | The stock benchmark, a core alone |
| `bench_tuned` | The tuned benchmark after validation, a core alone |
| `search` | Searching; two cores hardened, one in fine search |
| `backoff` | A core in back-off after a failed confirm |
| `waiting` | Thermal cooldown countdown |
| `curve` | Curve hardening tier (frequency cap set) |
| `validating` | Validation stage 4 of 7 |
| `validating_first` | The first validation pass, stage 2 (all cores) under way, before anything made validation start over |
| `hunting` | Crash hunt after a failed validation stage |
| `paused` | Paused by the tuner: the system is unstable at stock settings ("Fix the memory profile (EXPO/XMP)…") |
| `paused_owner` | `Paused by the owner.` |
| `stalled` | The pump stopped: paused with `Pump stopped (0 RPM for 10 s at <n> %).` (`Fan header <id> stopped (…).` for a header without a name), header `stalled` |
| `undecided` | `machine.undecided`: a paused session and the CPU question |
| `quarantined` | The PC crashed 3 times in a row right after resuming |
| `stopped` | A stopped session (stays in status, daemon idle) |
| `foreign` | A session this machine cannot load: stopped, `phase` null, no cores |
| `complete` | Session complete, results final; the clock check recommends −15 for core 7 |
| `complete_oneoff` | Complete; core 7's low gain was a one-off: checked, measured normally, nothing changes |
| `complete_nostretch` | Complete; no core gains too little: no clock check |
| `complete_owner_crashes` | As `complete_nostretch`, with the owner's session 1 crashes as the tuner stored them: cores 1 and 2 crashed once each in a single-core test (at −41 and −35), charged to nobody (`blamed` and `per_core` null), among their failures |
| `clock_check` | The clock check of core 7 under way (2 of 4 runs done; `--speed 1` to see it) |
| `checks_none` | Complete, and no test of the owner's own on record ("Run a test" empty) |
| `check_running` | Complete, and a test of the owner's own runs: zencurve bursts on each core at the sheet values, core 3 already failed |
| `check_crashed` | That test to its end: core 3 fails, core 6 crashes the machine (recorded after the reboot), core 7 not run. Each was alone under load: both values are capped |
| `check_failed` | The same with core 6 at 0: cores 3 and 6 fail, no crash (both capped; core 6 past its baseline, at +1) |
| `check_passed` | Prime95 AVX2 on each core: passed |
| `check_together` | zencurve bursts on all cores together for 30 min: failed, cores 3 and 6 named (several loaded: both not final, nothing capped) |
| `check_error` | Prime95 on each core, core 2 stopped by a thermal limit: `error` |
| `recheck_running` | "Recheck these values" under way: past the full passes, the cores alone, core 3 failed already |
| `recheck_control` | The recheck with core 6 at 0: cores 3 and 6 failed alone, the Prime95 control of core 3 runs |
| `recheck_failed` | That recheck to its end: cores 3 and 6 fail under zencurve's load (alone: capped) and pass under Prime95 |
| `recheck_crashed` | The recheck at the sheet values: core 3 fails, core 6 crashes the machine (each alone: both capped) |
| `recheck_passed` | The recheck a count short of every burst limit: every core passes alone, then all together |
| `recheck_error` | As `recheck_passed`, but core 0's step alone ends without a result (zc-torture could not prove a clean run): the cores together still run, the run ends `error` |
| `recheck_error_alone` | The same as recorded before this rule: the run ended after the cores alone, nothing ran together |
| `recheck_together` | As `recheck_passed`, but stopped while all cores together run |
| `recheck_pair` | As `recheck_passed`, but stopped while the best-rated pair runs together |
| `check_bench` | The benchmark of every core at the sheet's values, each alone, with clock and change against stock |
| `check_curve_shaper` | The Curve Shaper check run to its verdict (`--curve-shaper` decides which) |
| `check_contradicted` | The owner's session 1 (core 7 proven at −32, −30 on the sheet), then his run 11: Prime95 AVX2 large bursts, 30 min per core, the others at their offsets, High performance: core 7 fails at −30, FFT 5600K. Charged to core 7 alone, it caps the value: validated −29, sheet −27, note "Capped: failed at -30 in test run N (D Mon), although this session passed -32."; the session stays complete and final |
| `check_contradicted_many` | The same, then zencurve bursts at the (capped) sheet values on every core but 6 together, the tool naming core 3, then on cores 5 and 6 together, the machine crashing with no core named: cores 3, 5 and 6 not final (`contradicted`), core 7 capped |
| `validate_again_running` | `check_contradicted`, then "Validate again": session 2 runs, core 7 hardening again from −32 under Prime95 AVX2 large (one full pass), where it fails |
| `validated_again` | That session to its end: complete, core 7 proven at −31 and capped by run 11 to −29 (sheet −27, note "… although this session passed -31."); the old sheet stays in the history, capped the same way |
| `check_full_pass_running` | Prime95 AVX2 large on cores 0–2, each until one full pass (`coverage: full_pass`), core 1 under way |
| `check_full_pass` | The same on cores 5–7: 5 and 6 pass one full pass (26 FFT sizes), 7 fails at FFT 5600K |
| `check_full_pass_capped` | As `check_full_pass`, but core 5 reached the 45 min cap after 17 FFT sizes: no full pass |
| `recheck_full_pass_running` | The recheck (core 6 at 0) in its first stage: Prime95 AVX2 large full pass of core 2 under way |
| `recheck_full_pass` | That recheck to its end: core 7 fails its full pass at FFT 5600K; cores 3 and 6 fail alone, their Prime95 controls pass |
| `complete_unvalidated` | Session finished without validation (switched off in the settings): values stay provisional |
| `complete_nobench` | Session complete with `benchmark` off: no `session.bench` runs |
| `grace` | Complete with power off when finished: the grace countdown |
| `error` | Daemon cannot operate (Secure Boot on) |
| `crash` | Crash the running test now (API dark for `--downtime` seconds) |

| Endpoint | Effect |
|---|---|
| `GET /dev/console` | The current console pairing code and link |
| `POST /dev/devices` | Add three fake paired devices (a populated list) |
| `POST /dev/expire` | Every add-device code expires now; `?keys=1` also expires every device key |
| `POST /dev/stale?seq=counter,time` | The next signed requests are answered 401 `stale_counter` / `stale_time` in that order, whatever they carry (the retry rule: one retry for each on one request). `unpaired` in the list answers 401 `unpaired`: the UI keeps its key and shows "not accepted" |
| `GET /dev/tty` | A page that stands in for the tuner's own screen: the console code as QR and text |
| `POST /dev/fan?id=<header>&stuck=1` | The header's rotor stops (stalls after 10 s; `&now=1` at once); `stuck=0` frees it. Header ids are `nct6799-pwm1` … `nct6799-pwm4` (as in `/api/fans`); an unknown id answers 404 with the list |
| `POST /dev/fan?blind=<sensor ids>` | Those sensors cannot be read (a curve on only them goes to failsafe after 10 s; `&now=1` at the next tick); `blind=` clears |
| `POST /dev/fan?id=<header>&reject=curve.points.1,curve.sources.0` | The next PUT of that header is refused with errors at those fields (the UI cannot send an invalid curve itself: this shows where a refusal lands) |
| `POST /dev/fan?id=<header>&fallback=1` | The header carries a `reason` while it stays controllable (its BIOS mode was lost, it runs at full speed when not driven); `fallback=0` clears |
| `POST /dev/ui-build` | The status reports another `ui_build`, as after a new image (`?set=<16 hex>` for a given one; `?clear=1` leaves the field out, as a daemon from before it): an open page reloads itself, or shows "zencurve was updated. Reload" while a sheet or an input is in the way |
| `POST /dev/telemetry-busy?n=1` | The next `n` `GET /api/telemetry` answer 503 with `Retry-After: 1` (another history query runs) |
| `POST /dev/diag?next=503` | The next `GET /api/diagnostics` answers 503 (a run in progress); `next=500`: it did not finish in time |
| `POST /dev/streams?max=N` | At most N event streams; more get 503 with `Retry-After: 5` |

```sh
curl -X POST "http://127.0.0.1:8090/dev/jump?to=validating"
```
