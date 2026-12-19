# zencurved HTTP API

Served by `zencurved` on port 80, together with the web UI (static files from `web/`,
embedded in the binary). JSON everywhere; times are Unix milliseconds (`*_at`), durations
are seconds (`*_s`, numbers). Core numbers are BIOS core numbers (DESIGN.md I1). Maps keyed
by core use the core number as a string key (JSON objects).

## Auth

Reads (every `GET` except `/api/devices`) are open on the LAN. Everything that changes
state, and the device list, needs a **signed request** from a **paired device**. There is
no bearer token. Transport is plain HTTP, so nothing secret may ever be sent: the pairing
code reaches the browser optically (QR or typed), keys are derived on both sides, requests
are authenticated with HMAC-SHA256. `crypto.subtle` does not exist on plain-HTTP origins:
the UI carries its own SHA-256/HMAC.

Strings below are hashed as UTF-8; `‖` is concatenation; all hex is lowercase.

### Pairing code

20 characters of `ABCDEFGHIJKLMNOPQRSTUVWXYZ234567` (100 bits), shown as
`XXXX-XXXX-XXXX-XXXX-XXXX`. Input is normalized: uppercase, `-` and whitespace removed.
The secret `S` is the 20 ASCII bytes of the normalized code. `pairing_id` = first 16 hex
chars of `SHA-256("zc-pair-id-v1\n" ‖ S)`.

- **Console code:** always one, shown on tty1 (zencurve-console) as text and as a QR of
  `http://<primary IPv4>/#pair=<code without dashes>`. A URL fragment is not sent to the
  server. It is replaced at daemon start, when used, and every 5 minutes; the code it
  replaced stays valid for 60 s more, so a scan in progress still works.
- **Add-device codes:** registered by a paired device (`POST /api/devices/pairing`), valid
  5 minutes, at most 4 pending. Revoking a device drops the codes it registered.
- Every code is single use.
- **Device keys** expire after 30 days without an accepted request. `last_seen_at` never
  moves backwards, and while the machine's clock reads earlier than a device's
  `last_seen_at` (dead clock battery) nothing expires.
- **Recovery at the machine:** tty1 lists the paired devices (name, last seen) next to the
  pairing code (Status screen, `q`); `zencurved forget-devices` in the tty2 root shell
  removes them all, at once, also from the running daemon.

### POST /api/pair (open)

Request `{ "pairing_id", "client_nonce": <32 hex>, "name": "Pixel 8", "mac": <64 hex> }`
with `Content-Type: application/json` (anything else is 415) and, if an `Origin` header is
present, one that names this host (else 403). `name`: 1-40 characters after trimming, no
control, format (bidi, zero-width), line or paragraph separator, private-use or
unassigned characters.
`mac` = `HMAC-SHA256(S, "zc-pair-v1\n" ‖ pairing_id ‖ "\n" ‖ client_nonce ‖ "\n" ‖ name)`.

Response 200 `{ "device_id": <16 hex>, "server_nonce": <32 hex>, "confirm": <64 hex> }`.
- Device key `K` (32 bytes) =
  `HMAC-SHA256(S, "zc-device-key-v1\n" ‖ client_nonce ‖ "\n" ‖ server_nonce)`.
- `confirm` = `HMAC-SHA256(K, "zc-pair-confirm-v1\n" ‖ device_id)`. The client verifies
  it, stores `device_id` and `K`, and removes the fragment from the address bar.

Errors: 400 for a malformed `name` or `client_nonce`; 403
`{"error":"pairing code not valid","code":"bad_pairing"}` for an unknown,
used or expired code and for a wrong `mac` (same answer); 409 `device_limit` (16 devices,
counted after expired ones were removed). There is no attempt limit: at 100 bits it would
protect nothing, and it could be turned against the owner.

### Signed requests

`Authorization: ZC1 <device_id>:<counter>:<epoch>:<t>:<sig>`

`sig` = `HMAC-SHA256(K, "zc1\n" ‖ METHOD ‖ "\n" ‖ target ‖ "\n" ‖ counter ‖ "\n" ‖ epoch ‖
"\n" ‖ t ‖ "\n" ‖ hex(SHA-256(body)))`. `METHOD` is uppercase, `target` is the path plus
`?query` exactly as sent, `counter` and `t` are decimal integers of ASCII digits only (1
to 2^53-1, no sign, no leading zeros), `body` the raw bytes (empty for none).

- **Counter:** must be greater than the device's last accepted one. Clients send
  `max(last sent + 1, Date.now())`.
- **Clock:** `/api/status` carries `"clock": { "epoch": <8 hex>, "ms": <n> }`: `epoch` is
  random per daemon start, `ms` the daemon's monotonic clock. A request names the current
  `epoch` and the client's estimate of `ms` (last status value plus local time elapsed) as
  `t`. A request is good for 120 s around the server's clock, so one that was sent but
  never processed cannot be replayed later, and never after a daemon restart.

The server, in this order:
1. unknown, revoked or expired `device_id`: 401 `"code":"unpaired"`. The UI keeps its key,
   shows that this device is not accepted and offers to pair again (which replaces the
   key): answers are not authenticated, so one must never be able to delete a pairing;
2. `counter` not greater than the last accepted: 401 `"code":"stale_counter"` with
   `"last_counter": n` (the UI retries once with `n + 1`);
3. wrong `epoch`, or `t` more than 120 s from the server's clock: 401 `"code":"stale_time"`
   with `"clock": { "epoch", "ms" }` (the UI retries once with it);
4. reads the body (over 64 KiB: 413; not complete within 10 s: 408), checks `sig` in
   constant time: mismatch 401 `"code":"bad_signature"`;
5. stores the counter durably (`devices.json` replaced atomically and fsynced) and only
   then acts. A failed check never moves the counter. If the counter cannot be stored,
   the request fails with 500, except `pause`, `stop` and `DELETE /api/check`, which act
   first with the counter held in memory and store it afterwards (a full, dying or
   hanging stick must not block stopping).

Steps 1 to 3 happen before a body is read. A malformed or missing header is 401
`"code":"unpaired"`.

Test vector (code `K7QF-2M5X-PD4T-HW3A-Z6BN`, `epoch` `9f3a1c20`):

| Value | Hex |
|---|---|
| `pairing_id` | `6aaf215b6b978af4` |
| `client_nonce` | `000102030405060708090a0b0c0d0e0f` |
| `name` | `Pixel 8` |
| `mac` | `2e210134ab67f1ab84b20ee2b37f2cc29137049b6471576e9f6e3627e51309e4` |
| `server_nonce` | `f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff` |
| `K` | `972535063f3ef939055edbddef9bff9cf64265533cd3d4a898f491b23dccdd78` |
| `confirm` for `device_id` `0123456789abcdef` | `db8a0ff9e5b3e5a9c553abfcddd718ff29d12911e4f653cdabf2b4f741427028` |
| `sig`: `POST /api/session/pause`, counter `1765750142500`, `t` `86400000`, body `{}` | `410fff82938fb30a71c4ba6f9f31774ed3fb13113e99105d2b2b40f5602d4018` |
| `sig`: `GET /api/devices`, counter `1765750142501`, `t` `86401000`, no body | `22eda9d63d179f981bf8b12a590778a32389d89e722fe1431700002caadd03c8` |
| `wrapped` for new code `ZENC2URVE5PAIR7QCODE`, counter `1765750142502` | `e230566ad246134039e579b97b7d3e3040fca9c4` |
| `sig`: `POST /api/devices/pairing`, that counter, `t` `86402000`, body `{"wrapped":"e230566ad246134039e579b97b7d3e3040fca9c4"}` | `fb13b7eaef998648f874f19848f03ca97d89b6e62d7a8f823ec11137d6164b4c` |
| `pairing_id` of the new code | `8f3ed97479948a61` |

### Devices (signed)

- `GET /api/devices` → `{ "devices": [ { "id", "name", "created_at", "last_seen_at":
  ms|null, "current": true|false } ], "max": 16 }`. `last_seen_at` moves on every accepted
  signed request.
- `PATCH /api/devices/{id}` `{ "name" }` → the device row.
- `DELETE /api/devices/{id}` → `{}`. Deleting the own id unpairs this browser.
- `POST /api/devices/pairing` `{ "wrapped": <40 hex> }` → `{ "pairing_id", "expires_at" }`.
  The paired browser draws a fresh code with `crypto.getRandomValues`, sends
  `wrapped` = code bytes XOR the first 20 bytes of
  `HMAC-SHA256(K, "zc-wrap-v1\n" ‖ counter)` (`counter` = this request's), and shows the
  code as QR and text to the new device. 400 if the unwrapped bytes are not a code or the
  code is already pending; 409 `"code":"too_many_codes"` with 4 codes pending. The code is
  shown, never copied or sent: the UI offers no link or clipboard copy of it.

`devices.json` that cannot be read or parsed: the daemon starts with no devices and says
so on tty1 and in the log (I8); it does not exit.

### Local socket (the machine's console)

The daemon serves the same API on the Unix socket `/run/zencurve/local.sock`
(`<DIR>/run/local.sock` with `--simulate DIR`) for `zencurve-console` on tty1. The socket
has mode 0600 and is bound under a temporary name and renamed into place, so it is never
reachable with a wider mode; a connection whose peer (`SO_PEERCRED`) is neither root nor
the daemon's own user is closed unanswered. Requests on it are the owner at the machine
(DESIGN.md §5):

- every signed endpoint accepts them without `Authorization` (no pairing, no counter, no
  clock); the body limits and timeouts stay. `POST /api/devices/pairing` answers 409: the
  console has no device key to wrap a code with (a new device scans the console code);
- the `Host` header is not checked;
- `GET /api/console` (only here; 404 over TCP) →
  `{ "url": "http://<primary IPv4>/#pair=<code>" | null, "address": "http://<primary IPv4>/" | null,
  "code": "XXXX-XXXX-XXXX-XXXX-XXXX", "devices": [ { "name", "last_seen_at": ms|null } ],
  "max_devices": 16, "problem": null | "<sentence>" }`: what the console shows to pair a
  phone. `url` and `address` are null without a network address; `name` is printable
  ASCII (`?` for anything else, the console font has little more); `problem` says why
  the list is empty (`devices.json` unreadable, or every device removed by
  `forget-devices`).

Actions over the socket are logged as every owner action is ("… from a paired device",
below): the log does not tell the console from a phone.

### Host header

Requests whose `Host` is not an IP literal, the machine's hostname or `<hostname>.local`
get 421 with a body that says to use the address shown on the machine. That keeps another
website from reading the open endpoints through DNS rebinding. (Not on the local socket.)

### Log lines and device names

The event log is readable by anyone on the LAN, so it never contains a device name or a
pairing code and does not announce pairing windows. Actions are logged as coming from "a
paired device"; who is paired, and when each device was last seen, is in the signed device
list and on tty1.

### Errors

`{"error": "<human readable>", "code": "<machine readable>"}` (`code` only where named
here) with 400 (bad input), 401, 403, 404, 408 (body not complete in 10 s), 409 (state
does not allow it), 412 (precondition: tools missing, unsupported hardware), 413 (body
over 64 KiB), 415 (`/api/pair` without a JSON content type), 421 (`Host` not accepted),
500, 503.

### Connection limits

At most 16 connections per client address (more are closed at accept), 96 in total; 32
event streams in total and 8 per address. A refused stream gets 503 with `Retry-After: 5`.
Requests that send no header within 10 s are dropped; a body that is not complete within
10 s gets 408; a connection whose client reads nothing of a response for 30 s is closed.

### Response headers

Every response: `Content-Security-Policy: default-src 'self'; script-src 'self'
'wasm-unsafe-eval'; img-src 'self' data:; base-uri 'none'; form-action 'none';
frame-ancestors 'none'`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`.
Static files: `Cache-Control: no-cache`. The UI therefore has no inline scripts, no inline
`style` attributes (CSSOM from scripts is fine) and loads nothing from other origins.
`'wasm-unsafe-eval'` lets it compile its own WebAssembly (the QR reader); it allows no
`eval` of JavaScript.

## GET /api/status

```json
{
  "at": 1765750142500,
  "ui_build": "8c1f02d97a4be635",
  "daemon": {
    "state": "running",
    "reason": null,
    "since_at": 1765750000000,
    "version": "0.1.0",
    "simulate": false
  },
  "session": {
    "id": 3,
    "created_at": 1765740000000,
    "status": "running",
    "status_reason": null,
    "phase": { "kind": "validating", "stage": 4, "of": 7 },
    "reason": null,
    "validation_dirty": false,
    "poweroff_when_done": false,
    "max_offset": -50,
    "direction": "negative",
    "bench": {
      "stock": {
        "all_core": { "score": 18250.4, "effective_mhz": 5120.0, "package_w": 141.2, "max_temp_c": 88.5 },
        "single_core": { "0": { "score": 1420.9, "effective_mhz": 5540.0, "package_w": 52.0, "max_temp_c": 71.0 } }
      },
      "tuned": null,
      "margin": 2,
      "margin_steps": 2
    },
    "contradicted_cores": [],
    "validate_again_s": null,
    "validated_from": null
  },
  "test": {
    "id": 120,
    "label": "validation stage 4: load/idle transitions, all cores",
    "workload": { "kind": "transitions", "spec": { "backend": "mprime", "mode": "sse", "fft": "small" } },
    "stressed": [0, 1, 2, 3, 4, 5, 6, 7],
    "co": { "0": -39, "1": -40, "2": -35, "3": -30, "4": -32, "5": -29, "6": -9, "7": -34 },
    "freq_cap_mhz": null,
    "power_plan": "high_performance",
    "started_at": 1765750100000,
    "duration_s": 300,
    "full_pass_cap_s": null,
    "elapsed_s": 42.5
  },
  "wait": null,
  "cores": [
    {
      "core": 0,
      "phase": "hardened",
      "current": -39,
      "best": -39,
      "baseline": 0,
      "provisional": true,
      "in_test": true,
      "crash_count": 0,
      "thermal_aborts": 0,
      "tested_s": 1740,
      "hardening_tier": null,
      "perf": null,
      "note": null,
      "contradicted": null
    }
  ],
  "telemetry": {
    "at": 1765750142000,
    "tctl_c": 71.5,
    "package_w": 88.1,
    "vcore_v": 1.21,
    "core_mhz": { "0": 5450.0, "1": 5400.0 },
    "fans": [ { "id": "nct6799-pwm2", "name": "Pump", "rpm": 2890, "duty_pct": 100 } ]
  },
  "tools": [
    { "name": "mprime", "version": "30.19b20", "state": "verified", "progress": null, "error": null },
    { "name": "y-cruncher", "version": "0.8.7.9547", "state": "downloading", "progress": 0.42, "error": null },
    { "name": "stressapptest", "version": "system", "state": "verified", "progress": null, "error": null }
  ],
  "supervisor": { "present": false, "armed": false, "lost": false, "last": null },
  "watchdog": { "device": "sp5100-tco", "timeout_s": 20 },
  "clock": { "epoch": "9f3a1c20", "ms": 86400000 },
  "machine": { "id": 2, "undecided": false, "stock_check": { "passed_at": 1765741300000, "bench": null } }
}
```

- `at`: server time when this status was built. Clients count `wait.until_at` and test
  progress against it, not against their own clock (phone clocks drift; SSE carries no
  `Date` header).
- `ui_build`: 16 hex digits naming the web UI this daemon serves (every served file's
  path and bytes); the UI reloads itself when this differs from the value it saw at load.
- `daemon.state`: `starting` | `fetching_tools` | `idle` (no session) | `running` (a test
  runs) | `waiting` (cooldown, see `wait`) | `paused` | `quarantined` | `complete` |
  `error` (cannot operate; `reason` says why, e.g. unsupported CPU, Secure Boot on).
  `reason` is non-null for `paused`, `quarantined`, `error`. `fetching_tools`: no session
  yet and a tool is downloading or waits for the network. `checking`: the owner's test run
  (`POST /api/check`) is under way; the session, if any, stays as it is.
- `session`: null when no session exists. It stays set after `stop` and after completion,
  until the next `start`. `status` / `status_reason`: as in `/api/sessions` (the stop or
  pause reason stays visible, I8). A session this build or machine cannot load (another
  machine's, another snapshot version) is shown stopped with its reason, `phase` null and
  no `cores`. `phase.kind`: `preflight` (system check at stock
  offsets before tuning: all-core memory + CPU stress; a failure pauses with a "fix
  RAM/EXPO first" reason) | `searching` | `validating` | `hunting` | `paused` |
  `quarantined` | `complete`. For `validating`, `stage` is the upstream stage number
  (1-7) and `of` the number of enabled stages, so `stage` can exceed `of` when stages are
  disabled; `index` is the 1-based position among the enabled stages. In a session that
  validates another's values again (`validated_from` set), nothing is searched: while
  its cores harden again at their values, `phase` is `validating` with `stage` and
  `index` 0, before stage 1.
- `session.validated_from`: the id of the session whose values this one validates again
  (`POST /api/session/validate-again`), null for a session of its own. Such a session
  carries over each core's `crash_count` and other evidence, not the tests behind them:
  those are in that session's `tests` (follow `validated_from` again for an earlier
  one). Also in `/api/sessions` and `/api/sessions/{id}`.
- `session.max_offset`, `session.direction`: the running session's own search limit and
  direction (its config; the saved config under `/api/config` is the next session's).
- `session.bench`: the session's benchmark results, null when its saved state cannot be
  loaded here. `stock`: measured at the baseline offsets after the stock check (or taken
  over from the machine's stock check when that was skipped); `tuned`: measured once
  validation passed, with every core at its validated offset moved `margin` counts toward
  its baseline (what `/api/results` recommends by default). `margin` is in Curve Optimizer
  counts, the unit of `/api/results`' `margin`: compare those two. `margin_steps` is the
  same distance in fine steps, as the config has it (`bench_margin_steps`); the two differ
  when `fine_step` is not 1. Either result is null
  until measured, and stays null when the benchmark is switched off or could not run.
  A summary is `{ "all_core": <result> | null, "single_core": { "<core>": <result> } }`
  (all tuned cores loaded at once; each core alone, the others idle). A result:
  `score` (verified work per second, comparable only between runs on the same machine),
  `effective_mhz` (average effective clock of the loaded CPUs), `package_w` (average CPU
  package power), `max_temp_c`; the last three null when the machine does not report
  them. While a benchmark test runs, `test.workload` is `{ "kind": "bench" }`.
- `test.label` is written for people and used as a heading: it starts with a capital
  letter, has no full stop and no internal identifiers, e.g. `Core 2: fine search at -22`
  or `Validation stage 4: load/idle transitions, all cores`.
- `test`: null unless a test runs. `workload.kind`: `single` (+ `spectrum` bool) |
  `parallel` | `transitions` | `memory` (+ `mb_per_core`) | `soak` | `bench` (no `spec`:
  continuous verified compute load that measures throughput); `spec` as shown
  (`backend`: `mprime` | `y_cruncher` | `stressapptest` | `zencurve`; `mode`: `sse` | `avx` |
  `avx2` | `avx512`; `fft`: `smallest` | `small` | `large` | `huge` | `all` | `moderate` |
  `heavy` | `heavy_short`). `zencurve` is zencurve's own load-transition workload
  (`zc-torture`); no default configuration uses it, and it ignores `mode` and `fft` (it runs
  every instruction set the CPU has).
  `duration_s`: how long it runs; for a test that runs until one full pass of its tool's
  set of tests (see "Test runs"), how long it runs at least, and `full_pass_cap_s` how
  long at most (it ends between the two once the pass is done); `full_pass_cap_s` is null
  for every other test.
  `power_plan`: `high_performance` | `balanced`, as for a test run (`POST /api/check`).
  A session runs its validation tests whose load has idle in it (load/idle transitions,
  bursts, zencurve's own load) under `high_performance`; its search, benchmark and every
  other test under `balanced`, so stock and tuned scores stay comparable.
- `wait`: `{ "reason": "...", "until_at": ms }` during a cooldown, else null.
- `cores`: empty when `session` is null.
- `cores[].hardening_tier`: 0-based index into the session's `hardening_tiers` while the
  core hardens, else null. `hardening_t1`/`hardening_t2` alternate from tier to tier and
  do not number the tier.
- `cores[].perf`: what the benchmark says of the core's clock, as in `/api/results`.
- `cores[].note`: a sentence on the core's value, else null: a positive value
  (`Needs more voltage than stock with your boost override.` or `Needs more voltage than
  stock: unstable at 0.`), or a core unstable at every positive value allowed
  (`Unstable even with +10, the most voltage positive offsets may give.`), and a value a
  test run capped (`Capped: failed at -30 in test run 11 (18 Dec), although this session
  passed -31.`, after any other sentence; see `validated` in `/api/results`). Also in
  `/api/results` `cores[]` and `/api/sessions/{id}` `cores[]`.
- `cores[].contradicted`: a test run (`POST /api/check`, a recheck included) of this
  machine that ended after the session started failed the core, or crashed the machine
  with it under test, at an offset as aggressive as the core's value in `/api/results`
  at the session's default margin, or less aggressive (with `direction` negative: an
  offset at or above that value). Then that value is not final, whatever the session
  says. The latest such failure, else null:
  `{ "run_id": 11, "at": ms, "offset": -30, "workload_label": "Prime95 AVX2 large",
  "message": "FATAL ERROR: Rounding was 0.4999999695, expected less than 0.4", "unit":
  "5600K" }`. `at`: when the step ended (a crash: the run's last sign of life);
  `message`: the tool's words (a crash: `The machine crashed during it.`); `unit`: the
  FFT size (Prime95) or test (y-cruncher) the tool was at, null when it did not say. A
  failure at a more aggressive offset says nothing about the value. A failure or crash
  that named no core (several cores loaded together, a machine check naming none)
  contradicts every core loaded then, when each of them ran at its value or less
  aggressively (a core not on the sheet does not count either way); its `message` says
  so: `The machine crashed while cores 0-7 ran at their values; no single core was
  named.` If one of them ran deeper than its value, it says nothing. A failure that
  caps the core's value (see `validated` in `/api/results`) never contradicts it: the
  capped value lies beyond it. A later session
  starts with none (it started after the failure). `session.contradicted_cores` lists
  the cores with one, ascending; empty when none. Also in `/api/results` (at the margin
  asked for) and `/api/sessions/{id}` `cores[]`.
- `cores[].phase`: `not_started` | `coarse_search` | `fine_search` | `settled` |
  `confirming` | `confirmed` | `failed_confirm` | `backoff_preconfirm` |
  `backoff_confirming` | `hardening_t1` | `hardening_t2` | `hardened` | `excluded` (taken
  out by the user: stays at `baseline`, is never the core under test, `best` null,
  `provisional` false). `best` may be null; it is capped by test runs as `validated` in
  `/api/results`.
  `provisional` stays true until the session completes all validation (I9).
- `telemetry` fields may be null (sensor missing). `telemetry.fans`: every header that
  reports a speed above 0 or is set to `fixed`; empty when fan control is unavailable.
- `tools[].state`: `missing` | `waiting_for_network` | `downloading` (`progress` 0..1) |
  `verified` | `failed` (`error`). The daemon starts before the network is up: until
  there is a default route and the download hosts resolve, a tool that has to be fetched
  is `waiting_for_network` and nothing is tried. With the network up, a failed download
  is tried again after 10 s, then 20 s, 40 s, and every 60 s from then on.
- `machine`: the same object as in `/api/system`, repeated here so an open page learns
  about an undecided CPU, or its answer, from the stream. `id` null without a store.
  `stock_check`: see "Stock check" below.
- `check`: this machine's newest test run (see "Test runs"), the same object as in
  `/api/checks`, or null when it has none. It stays after the run ended, so every open
  page learns the outcome, and a crash, from the stream. While one of its steps runs,
  `test` is that step's test (label `Check: core 3 alone at -22, the others idle` or
  `Check: cores 0-7 together`) and `cores[]` (the session's rows) do not change.
- Every `reason` and `status_reason` is one or more sentences for the owner: capital
  letter, full stop, no configuration key or internal identifier, and no state name as a
  prefix (`Quarantined: …`): the state is its own field.
- `supervisor.armed`: the daemon is heartbeating, or the device may still be armed (a
  disarm is owed). `supervisor.lost`: a device was present and its port vanished.
- `supervisor.last`: `{ "at": ms|null, "cause": "...", "outcome": "..." }` or null.

## GET /api/stream (Server-Sent Events)

- `event: status` — the `/api/status` JSON, once per second and on every change.
- `event: log` — one narrative line: `{ "id": 812, "session": 3, "at": ms, "level":
  "info"|"warn"|"error", "core": 6|null, "message": "..." }`.

`log` events carry `id: <log id>`; `status` events carry no id. A connection without
`Last-Event-ID` starts after the newest line (no replay): a client loads history from
`/api/events` and connects afterwards. On reconnect the browser sends `Last-Event-ID` =
last `log` id and the server replays the newer lines.

## GET /api/results?margin=2

```json
{
  "session_id": 3,
  "machine": 2,
  "complete": false,
  "margin": 2,
  "cores": [
    { "core": 0, "phase": "hardened", "validated": -39, "provisional": true, "recommended_bios": -37, "perf": null },
    { "core": 1, "phase": "hardening_t2", "validated": null, "provisional": true, "recommended_bios": null, "perf": null, "note": null, "contradicted": null }
  ],
  "contradicted_cores": [],
  "text": "Core 0: -37\nCore 1: (not finished)\n..."
}
```

`?session=<id>` returns the results of any past session, also of another machine's
(history; `session_id` in the answer says which). Without it: this machine's latest.

`validated` = best proven offset (null if none yet). A test run of the session's machine
(`POST /api/check`, before or after the session) counts like a failure the session found
itself when it failed the core at a known offset under a stress load (a calculation
error or wrong result, a crash or a machine check) with that core alone loaded, or with
a machine check naming it alone (`fail_class` `mce`, also with other cores loaded), and
ran under the session's BIOS (a run from before zencurve recorded the BIOS of test
runs: any BIOS of the machine). Not runs stopped by the owner, thermal stops, tool or
apparatus errors, benchmark, memory and Curve Shaper check runs, a failure of several
cores loaded together that the tool alone names one core for or that names none, and
at offset 0 a crash of the machine, a machine check or a step stored without its
`fail_class` (at stock those are no Curve Optimizer problem, as the tuner holds).
Such a failure at the session's value or less aggressive (with `direction` negative: at
or above it) caps it: `validated` is then one count short of the least aggressive such
failure (failed at -30: -29; failed at +2: +3), but never past the session's
`max_positive_offset` (a core that failed at +10 with a limit of +10 stays at +10 on the
sheet, and its note says it may not be stable even there: `Capped at +10, the most
voltage positive offsets may give: failed at +10 in test run 15 (18 Dec), although this
session passed +8. It may not be stable even there.`), and `note` says so (the day is UTC). The
cap only moves a value toward safety, so it needs no validation again and changes
neither `provisional` nor `complete`. A failure more aggressive than the value changes
nothing. `recommended_bios` = `validated` moved `margin` counts toward the core's
baseline (its offset when the session started: 0, or the BIOS's own value in a session
with `inherit_current`), never crossing it; when a test run failed the core at or past
its baseline, the cap lies past it and the margin goes on from the cap, further toward
safety. A recheck (`"preset": "recheck"`) tries these values. `margin`
0-10; without the parameter it is the session's benchmark margin (its config's
`bench_margin_steps` fine steps, 3 counts by default; a session stored without the setting
ran at 2). The tuned benchmark backs off by
the same rule, so the values recommended by default are the ones it was measured at
(a capped value excepted: `perf.offset` says where it was measured).
404 if no session.

`perf` (also in `/api/status` `cores[]` and `/api/sessions/{id}` `cores[]`): what the
benchmark says of the core's clock, null until the core was measured alone at stock and
at its tuned value with a clock reading in both.

```json
{
  "offset": -30, "gain_mhz": 46.2, "expected_mhz": 195.6, "suspect": true,
  "clock_check": [
    { "offset": -30, "score": 439846.0, "effective_mhz": 5548.0 },
    { "offset": -22, "score": 447102.0, "effective_mhz": 5640.1 },
    { "offset": -15, "score": 452377.0, "effective_mhz": 5691.8 },
    { "offset": -7, "score": 444519.0, "effective_mhz": 5601.3 }
  ],
  "checked": true, "recommended": -15
}
```

- `offset`: the offset the tuned benchmark ran the core at. `gain_mhz`: its single-core
  clock there minus at stock. `expected_mhz`: what the other cores' gain per count
  predicts for this core's depth; null when fewer than 2 other cores are 10 or more
  counts from their baseline.
- `suspect`: the core gained far less than expected (less than 40 % of an expected gain
  of 60 MHz or more), which is what a core does that slows its own clock because its
  voltage is too low. Its clock is then checked: the core alone at `offset` again and at
  3/4, 1/2 and 1/4 of the way to its baseline. `clock_check` lists those runs in the
  order measured (`effective_mhz` null when the clock could not be read); `checked` is
  true once the check finished and was decided. A suspect core with `checked` false was
  not checked (a session completed before this version) or its check was cut short;
  `POST /api/session/check-performance` runs it.
- `recommended`: set when a shallower offset was more than 1 % faster than `offset`:
  the least aggressive measured offset within 0.5 % of the fastest. `recommended_bios`
  is then that offset, without a margin on top, unless the margin asked for gives a
  value nearer to the baseline. `validated` stays the best proven offset. Null when the
  re-run measured normally or nothing was checked.

`cores[].contradicted` and `contradicted_cores`: as in `/api/status`, held against
`recommended_bios` at the margin of this answer: a test run that failed a core at that
value or less aggressively after the session started makes it not final. The values are
final only when `complete` is true and `contradicted_cores` is empty.

`text` marks values a later test failed (`Core 7: -27 (not final: a later test failed
it)`), provisional values (`Core 0: -37 (provisional)`) and excluded cores
(`Core 3: (excluded)`; `validated` and `recommended_bios` null), writes positive values
with their sign as the BIOS does (`Core 3: +4`) and adds a core's `note` after its value
(`Core 3: +4 – Needs more voltage than stock: unstable at 0.`).
`complete` is true only when the session completed AND no core is provisional. A session
can complete with provisional values (validation off, or a stage could not run): then
`/api/status` shows `session.phase.kind` `complete`, `cores[].provisional` true and the
reason in `session.reason`.

## GET /api/events?after=<id>&limit=<n>

`{ "events": [ <log line> ... ], "next_after": 812 }` — ascending ids, `limit` default 200,
max 1000.

`GET /api/events?tail=<n>` returns the newest `n` lines (ascending ids, max 1000);
`next_after` = the newest id.

## GET /api/telemetry?from=<ms>&to=<ms>&points=<n>

The telemetry the box kept, also while no page was open and across restarts: every 1 s
sample of the last 60 minutes in memory, and 5 s rows for 14 days in `telemetry.db` next
to the store (a crash loses at most the last 10 s of the file). `to` defaults to now,
`from` to `to` − 10 min; `points` defaults to 600, at most 2000. 400 when `from` is after
`to`, `points` is below 1, or a value is not a number. One request is answered at a time:
503 with `Retry-After: 1` while another one is.

```json
{
  "from": 1765900000000,
  "to": 1765900600000,
  "step_ms": 1000,
  "persistent": true,
  "rows": [
    { "at": 1765900000000, "boot_id": "6f0c…", "tctl_c": 71.4, "tctl_max_c": 73.0,
      "package_w": 88.2, "vcore_v": 1.231, "clock_mhz": 5450, "core_mhz": { "0": 5450, "1": 5380 },
      "core": 3, "fans": [ { "id": "nct6798-pwm2", "rpm": 1180, "duty_pct": 42 } ] }
  ],
  "boots": [ { "boot_id": "6f0c…", "first_at": 1765890000000, "last_at": 1765900600000 } ]
}
```

- `rows`: ascending `at`; each averages the samples of an interval starting at `at`
  (1 s from memory, 5 s from the file; wider when there are more than `points`, then the
  server averages them into equal intervals). `tctl_max_c` is the interval's highest
  Tctl. A row never mixes two boots (unless `points` is smaller than the number of boots
  in the range). Values are null when no sample of the interval had them.
- `clock_mhz`: the highest clock among the cores under test, among all cores when no
  test runs. `core`: the core under test when the interval had exactly one, else null
  (none, or several). `fans`: every header `telemetry.fans` of `/api/status` showed.
- `step_ms`: the rows' nominal spacing; a distance above 2 × `step_ms` is a gap (the
  daemon was not running, or the box was off).
- `boots`: every boot with samples in the range, oldest first, with its first and last
  sample time (not cut to the range): a new `boot_id` is a restart of the machine.
- `persistent`: false when `telemetry.db` cannot be used (full disk, a write that failed:
  one warning in the log); then only the last 60 minutes exist. A file found broken when
  the daemon starts is renamed to `telemetry.db.corrupt-<unix ms>` (the newest such copy
  only) and a new one started.

## GET /api/sessions, GET /api/sessions/{id}

List: `{ "sessions": [ { "id", "machine", "created_at", "updated_at", "status",
"status_reason", "cpu_model", "bios_version", "cores_done", "cores_total",
"validated_from" } ] }` (`validated_from`: as `session.validated_from` in
`/api/status`), newest first; `?machine=<id>` limits it to one machine. `status`:
`running` | `paused` | `quarantined` | `completed` | `stopped`; `status_reason` is set for
paused, quarantined and stopped.

Detail: the list fields plus `"cores": [ <status core row> ]` and `"tests": [ { "id",
"label", "verdict": "pass"|"fail"|"thermal"|"startup"|"apparatus"|"cancelled"|"crash"|
"interrupted", "cores": [..], "co": { ... }, "started_at", "ended_at", "message":
null|"...", "per_core": null|{ "<core>": "pass"|"fail"|... }, "blamed": null|<core>,
"coverage_goal": "timed"|"full_pass", "coverage": null|{ "units_done": ["4K", …],
"full_pass": true|false, "last_unit": null|"5600K" } } ]` (newest first: the newest 200,
or the newest `n` with `?limit=<n>`; `?limit=0`: every test of the session, for marks
that must cover the whole session, such as each core's failures and crashes).
`coverage_goal`: `full_pass` for a test meant to run until one full pass of its tool's
set of tests (it then passed without one when `coverage.full_pass` is false or
`coverage` is null), else `timed`. `coverage`: how much of its set of tests a Prime95 or
y-cruncher test ran, as the tool reported it (`units_done`: the FFT sizes or y-cruncher
tests finished, in order; `full_pass`: every one of the set ran at least once;
`last_unit`: the one it was at when it ended); null for other loads, a crash, and when
the tool did not say. `crash`: the machine died mid-test (recovered after the
reboot); `interrupted`: the daemon restarted mid-test without a reboot. Both have
`ended_at: null`. `verdict` is the whole test's; in a test of several cores `per_core`
says how each stressed core did (the verdict names as above, from the test's report;
null for `crash` and `interrupted`). It lists only the cores the tool judged: when one
core fails, the others' loads are stopped at once and those cores are absent (not
judged, neither passed nor failed). `blamed` is the core the tuner charged with the
result: the core it backed off for a failure, a machine check or a crash. That is not
always the core the report names (validation stage 4 charges the most aggressive core; a
machine check naming another core charges that core, even on a pass). `blamed` is null
when nobody was charged: a pass, a failure or machine check at stock settings (preflight,
stock benchmark), a crash the tuner cannot pin on one core yet, machine checks alone
naming several cores, an interruption. Rows recorded before this version: the core a
`fail` named, null for a crash. `cores_done`/`cores_total` are null when the session's saved state does
not fit this machine. `GET /api/sessions/{id}?core=<n>` limits `tests` to those that
stressed that core (the per-core offset history), the newest 200 or as `?limit` says.
A `limit` that is not a number is 400. Detail also carries `"bench"`, as
`session.bench` in `/api/status`. Its `cores[].contradicted` is as in `/api/status`, for
that session.

## GET /api/system

```json
{
  "cpu": {
    "model": "AMD Ryzen 7 7700X 8-Core Processor",
    "generation": "zen4",
    "cores": [ { "core": 0, "cpus": [0, 8], "ccd": 0, "ccx": 0, "max_mhz": 5450, "rating": 196, "rank": 1 } ],
    "x3d_ccds": []
  },
  "smu": { "version": "84.79.204", "co_range": [-50, 30] },
  "bios": { "vendor": "American Megatrends Inc.", "version": "3854", "date": "04/03/2026", "board": "ROG STRIX X670E-E GAMING WIFI" },
  "firmware_setup": true,
  "kernel": "6.17.0-zencurve",
  "boot_id": "7b79c162-a27d-4441-b7c9-a7465da34c5b",
  "network": { "hostname": "zencurve", "addresses": ["192.168.1.50"] },
  "machine": { "id": 2, "undecided": false, "stock_check": null },
  "exchange": { "present": true, "written_at": 1765741300000, "error": null }
}
```

Any field the daemon cannot determine is null. `machine.id` is this machine's row in
`/api/machines` (null when the daemon runs without its store); `undecided` is explained
there, `stock_check` below.

- `cpu.cores[].rating`: the core's rating as fused at the factory (ACPI CPPC
  `highest_perf` of its first CPU; null when unreadable). `rank`: 1 = the best-rated core;
  equal ratings share a rank and the next rank follows without a gap (196, 196, 191 rank
  1, 1, 2); null without a rating. Windows and Linux give light work to the
  highest-rated cores first; rank 1 is the CPU's best core as fused at the factory. With
  `--simulate` the ratings are a 7700X's (196, 196, 191, 166, 176, 171, 186, 181,
  repeated for more cores).
- `firmware_setup`: the firmware can be asked to open its setup at the next start (the
  EFI variable `OsIndicationsSupported` has bit 0, EFI_OS_INDICATIONS_BOOT_TO_FW_UI);
  false when the variable is missing (not booted with EFI, or no support). `POST
  /api/power` `firmware` needs it. With `--simulate` true unless the file
  `sim-no-firmware-setup` was in the directory at start.
- `curve_shaper`: `{ "supported": bool, "reason": string|null, "check": {…}|null }`.
  `supported`: the Curve Shaper can be written on this CPU (the SMU firmware it was
  analysed on, with the capability; only read-only questions are asked to find out);
  `reason`: why not, in a sentence, else null. `check`: this machine's newest Curve
  Shaper check result (below), null before the first: `{ "verdict": "works" | "no_effect"
  | "unclear" | "unmeasurable" | "refused", "baseline_v": 1.212, "reference_v": 1.247, "shaper_v":
  1.243, "source": "cpu_driver" | "board_sensor" | "simulated" | null, "at": ms }` (mean
  Vcore in volts of each phase; null without a reading). With `--simulate` the CPU has a
  Curve Shaper only when the file `sim-curve-shaper` was in the directory at start (its
  text `no_effect`: one the CPU ignores; `refused`: one whose SMU refuses every write with
  status 0xfd, each refusal a line of `sim-curve-shaper-refusals`).
- `exchange`: the ZENCURVE drive (below). `present`: the stick has it; `written_at`: when
  the readable copies were last written there in this run of the daemon (null before the
  first); `error`: why the last attempt to use the drive failed, in a sentence (cleared
  by the next success), else null. With `--simulate` there is no drive: `present` false.

**The ZENCURVE drive.** The stick's visible FAT32 partition (GPT name
`zencurve-exchange`, volume label `ZENCURVE`), readable on any PC. The daemon uses it
only on the disk it booted from, and mounts it only for short moments at
`/run/zencurve/exchange`, never while a test runs: a test that would start waits until
it is unmounted (30 s at most), and a drive being repaired gives way to a test before it
is mounted. A drive that was not cleanly unmounted is repaired (`fsck.fat -a`) before
the daemon writes to it; one a stopped daemon left mounted is unmounted when the daemon
starts. The live data stays on the data partition.
- `tools/`: at start, before any download, a stress tool that is not installed yet is
  installed from its official archive in this folder: the file name of the download
  (`p95v3019b20.linux64.tar.gz`, `y-cruncher.v0.8.7.9547-static.tar.xz`) with the
  pinned SHA-256; a file with another hash is ignored and the log says so. Without a
  network, the 412 that refuses a session or a test run because of a missing tool names
  the file to copy there.
- Readable copies (UTF-8 text): `results/machine-<id>/session-<id>.txt` for every
  session (the BIOS entry sheet at the session's default margin, why each core has its
  value, the benchmark stock vs tuned), `results/latest.txt` (the newest session's),
  `runs/latest.txt` (this machine's newest 10 test runs with their steps and verdicts)
  and `diagnostics/latest.txt` (the text of `GET /api/diagnostics`). They are written
  when the daemon starts, when a session completes, when a test run ends, after
  diagnostics were collected (also once by the daemon itself at start, after its crash
  recovery), and when the daemon stops (at most 10 s). A file whose text did not change
  is not written again.

**Curve Shaper.** Its values live in the SMU and cannot be read back; a restart rebuilds
them from the BIOS settings. Before a session starts or resumes (also when a running
session goes on after a restart) and before every test run, the daemon sets all 15
cells to 0 when the CPU has one, and logs `Curve Shaper set to 0 on all 15 cells (the
BIOS value cannot be read back; keep Curve Shaper on Auto in the BIOS while tuning).`
Nothing is written on a daemon start by itself. When the CPU's SMU refuses a Curve
Shaper write (status 0xfd, "rejected: prerequisite not met"; seen on a 7700X), the
daemon sends no Curve Shaper write again until the next restart, says so once (Info),
and keeps `refused` as the machine's Curve Shaper check result (all readings null):
`This CPU's firmware refuses Curve Shaper changes at runtime, so zencurve cannot set or
zero it here. Keep the Curve Shaper on Auto in the BIOS (or keep the same values) while
tuning and when entering the results.`

**Curve Shaper check** (`POST /api/curve-shaper/check`, signed, empty body or `{}`; or
`POST /api/check` with `{ "preset": "curve_shaper" }`): does this CPU act on the Curve
Shaper? A test run (`preset` `"curve_shaper"`, in `/api/checks` like any other) on the
best-rated core (`rank` 1, the lowest number of equals): Prime95 SSE, small FFT on that
core alone at a capped clock (4.5 GHz, lower on a CPU that cannot boost that far),
every other core idle, every core at Curve Optimizer 0, three steps of 16 s (`role`
`baseline`: the Curve Shaper at 0; `reference`: Curve Optimizer +10 on the loaded core;
`shaper`: the Curve Shaper +10 on all 15 cells), mean Vcore over the last 10 s of each
(`vcore_v` of the step). Only positive values: more voltage than stock. The Curve
Shaper goes back to 0 after its step and when the run ends, however it ends. Verdict:
Curve Optimizer +10 moved Vcore by less than 10 mV (or no reading) → `unmeasurable`; the
Curve Shaper's shift is at least half of that → `works`; 15 % or less → `no_effect`;
else `unclear`; the SMU refused the Curve Shaper (in this boot, or at its `shaper` step)
→ `refused`: the run ends without its remaining steps (`not_run`), state `passed` when
every step it ran passed, the sentence above in `reason`. A run that passed keeps the result on the machine profile
(`/api/system` `curve_shaper.check`) and says it in `reason` (`The Curve Shaper works on
this CPU: +10 on all 15 cells raised Vcore by 31 mV, Curve Optimizer +10 by 35 mV. …`).
It also runs once per machine as part of the machine's first session: on a CPU that has
a Curve Shaper, for a machine that never ran one, `POST /api/session/start` starts it
right after the session (`Test run N started by the first session on this machine: …`),
before the session's first test; the session goes on when it ends, however it ends, and
its lines are in the session's log. While it runs, session commands answer 409 `A test
run is under way: stop it first.` (`DELETE /api/check` ends it). It never starts on an
idle machine by itself. The answers of `POST /api/curve-shaper/check` are those of `POST
/api/check`; 409 with `reason` when the CPU has no Curve Shaper to write.

## Stock check: DELETE /api/machine/stock-check (signed)

Before a session tunes anything it checks that the machine is stable at stock settings
(the preflight: memory and all-core CPU stress at the baseline offsets) and measures the
stock benchmark. A machine does that once: when it passed, the daemon keeps the result in
the machine's profile, and the next session on this machine skips both, with one log line
that says so, and takes over the stock benchmark.

The result counts only for the machine as it was: the same BIOS version, the same memory
speed (as the firmware reports it; a changed memory profile shows there) and the same CPU.
It also counts only for a session that starts from the same baseline offsets. Anything
else, and the session checks again.

- `machine.stock_check` (in `/api/status` and `/api/system`): `{ "passed_at": ms, "bench":
  <benchmark summary> | null }` when this machine, as it is now, has passed; else null.
- `DELETE /api/machine/stock-check` → 200 `{}`: forgets it, so the next session runs the
  stock check again ("run it again on next start"). Also 200 when there was none. A
  session that is running keeps going; 412 when the daemon runs without its store. 409
  while the session is still in its stock check (running it, or paused before it
  passed): its result is kept when it passes, so forgetting now would not last.
- The daemon forgets it by itself when a session fails at stock settings (a preflight or
  stock benchmark failure, or a crash during either): the next session checks again.

## Diagnostics: GET /api/diagnostics (signed)

One text for the owner to read or send along when something is wrong. Signed, because it
names the hardware and shows the system journal.

200 `text/plain; charset=utf-8`, at most about 2 MiB:
- when it was made, daemon version and state, host name and addresses, machine profile,
  session and running test;
- the `zencurved probe` report (the same code as the command in the tty2 shell): BIOS,
  CPU, SMU version and Curve Optimizer range, sensors, a row per core with its current
  offset, cgroups, the kernel log's readability, watchdog, tools;
- the last 400 journal lines of this boot and of the boot before it, and the kernel's
  warnings and errors of this boot (newest 2000), with monotonic time stamps.

It reads only. Collecting takes a few seconds; every part has a time limit and a size
limit, and what could not be had is said in the text. One run at a time: a second request
meanwhile gets 503 with `Retry-After: 5`; 500 if the text is not there within 90 s.
With `--simulate` the probe part describes the simulated machine and the journal is not
read. The text is also copied to the ZENCURVE drive as `diagnostics/latest.txt`.

## Machines: GET /api/machines, PATCH /api/machines/{id}, POST /api/machine

The stick keeps a profile for every machine it has run on (DESIGN.md I11). A machine is a
board plus a CPU:

- **Board:** the firmware's system UUID; if that is missing or a known placeholder, the
  board serial; if that is a placeholder too, the hardware address of a network adapter
  that is part of the PC (on the PCI bus with a permanent address; USB adapters do not
  count, they move between PCs); only then vendor and board name alone (`"weak"`). Two
  PCs of the same model with a weak identity cannot be told apart: the log says so
  whenever a session is resumed on one.
- **CPU:** model, family/model/stepping and, where the processor and BIOS expose one, its
  serial number (PPIN). Without a serial number the CPU's per-core performance ratings
  (the fused preferred-core values) serve as a fingerprint: different ratings mean a
  different chip or a BIOS that changed them, equal ratings prove nothing.

```json
{
  "machines": [
    {
      "id": 2,
      "current": true,
      "name": null,
      "label": "ASUS PRIME B650M-K · Ryzen 7 7700X",
      "board": { "vendor": "ASUSTeK COMPUTER INC.", "name": "PRIME B650M-K", "id": "strong" },
      "cpu": { "model": "AMD Ryzen 7 7700X 8-Core Processor", "id_kind": "fingerprint" },
      "first_seen_at": 1765740000000,
      "last_seen_at": 1765750142500,
      "sessions": 3,
      "last_completed_session": 3,
      "tests": 1620,
      "tested_s": 61200,
      "crashes": 9
    }
  ]
}
```

- `board.id`: `strong` | `weak`. `cpu.id_kind`: `ppin` | `fingerprint` | `none`. The
  identifiers themselves are not served: reads are open on the LAN.
- `name`: given by the owner (`PATCH`, signed, `{ "name": "…" | null }`, at most 40
  characters, same character rules as device names); `label` is generated.
- Totals cover the machine's sessions; `last_completed_session` null if none.

Which profile a boot gets:
1. Board and CPU serial number both match a profile: that profile.
2. No profile matches the board and CPU model: a new profile. Nothing is carried over.
3. Board and model match, the CPU has no serial number, and the ratings equal the
   profile's: that profile.
4. Board and model match but the serial number differs: a new profile (the CPU was
   replaced).
5. Board and model match, no serial number, ratings differ: `machine.undecided` true.
   Until the owner answers, nothing of that profile's session reaches the CPU: `stop`
   ends the session without writing its resting offsets, core actions answer 409.
   The daemon uses the existing profile's fan settings and kernel option (same board), but
   a session of that profile is paused with the reason `The CPU's per-core ratings differ
   from when this session was saved: the CPU was replaced or a BIOS update changed them.`
   and `start`/`resume` answer 409 until the owner answers `POST /api/machine` (signed):
   `{ "cpu": "same" }` keeps the profile and records the new ratings; `{ "cpu": "new" }`
   creates a new profile, and the old one's sessions become history. 409 if nothing is
   undecided.

What a profile holds, and what happens on another machine:

| Data | Belongs to | On a machine without it |
|---|---|---|
| Sessions, tests, events, machine checks | machine | Listed as history; never resumed, no offset from them is written |
| Tuner config for the next session | machine | Defaults |
| Fan settings | machine | Every header on `bios` |
| Fan kernel option (`access.allowed`) | machine | Not allowed. If the add-on is on the stick from another machine, the daemon removes it at start, does not load the fan controller's driver in this boot, and re-adds it when a machine that allowed it boots again (effective one boot later) |
| Paired devices, downloaded tools | stick | Same everywhere |

## GET /api/config, PUT /api/config

GET: `{ "config": <TunerConfig>, "defaults": <TunerConfig> }`. TunerConfig is the
zc-tuner config serialized as JSON (snake_case field names; see `crates/zc-tuner/src/config.rs`).
PUT (signed): body `<TunerConfig>` → 200 `{ "config": ..., "warnings": [..] }` or 400
`{ "error": "invalid config", "errors": [ { "field": "<config key>" | null, "message":
"..." } ] }`. `field` is the TunerConfig key the UI marks (for nested values the key path,
e.g. `hardening_tiers.2.fft`); `message` is a sentence that does not repeat the key
(`"Must be at least 1."`). `warnings` have the same shape. Applies to the NEXT session
only.

## POST /api/session/start | pause | resume | stop

All signed.
- `start`: body `{}` or `{ "config": <TunerConfig> }` → 200 `{ "session_id": n }`; 409 if
  a session is active (running/waiting/paused/quarantined); 412 if tools are not verified
  or the hardware is unsupported.
- `pause`: 200 `{}`; the running test is cancelled and re-planned on resume; 409 if
  nothing runs. The reason is exactly `Paused by the owner.`; the UI tells an owner pause
  from a pause by the tuner by this text.
- `resume`: 200 `{}`; 409 unless paused or quarantined.
- `stop`: ends the session (status `stopped`, offsets back to stock); 409 if none.

## POST /api/session/check-performance (signed)

Body `{}` → 200 `{}`. Measures a completed session's tuned values again: this machine's
newest session, completed, is opened again, runs the tuned benchmark and the clock check
of every core that gains too little (see `perf` under `/api/results`), and completes
again with the results updated. Meanwhile it is a running session like any other
(`session.status` `running`, pause, resume and stop work, a crash is recovered); a
failure during the check makes the results provisional and the session validates again
before it completes.

- 409 with the reason in `error` when the session is not complete (running, waiting,
  paused or quarantined), when this machine's newest session was stopped or there is
  none, when the saved session cannot be loaded by this version, during the power-off
  countdown, and when the tuner refuses (the session is not validated, the benchmark is
  switched off in its config, or it has no stock benchmark to compare with).
- 412 when the daemon cannot operate or the tools are not verified, as for `start`.
- "Power off when done" is switched off by it: it belonged to the completion that
  happened. Switch it on again (`/api/session/options`) to power off after the check.

## POST /api/session/validate-again (signed)

Body `{}` → 200 `{ "session_id": n }`. Puts the values of this machine's newest session
through validation again, for instance after a test run made one not final
(`contradicted`). It starts a new session `n` from that session's state: every core's
value, baseline, crash and machine check evidence, the stock check and stock benchmark,
and which cores are excluded are carried over; every core that is not excluded goes
through hardening again from its value, then the whole validation runs from its first
stage, then the tuned benchmark. Hardening follows the current settings (`/api/config`:
`hardening_tiers`, `tier_pass_cap_seconds`, `confirm_pass_cap_seconds`; invalid ones:
412); every other setting stays the session's own. A failure backs a core off as in any
session, so a value can only stay or become less aggressive. The new session runs like
any other
(pause, resume, stop, crash recovery, "power off when done" off until switched on) and
starts without the earlier test runs' failures (it started after them). The old session
stays in the history as it was, its results and `contradicted` included.

- `session.validate_again_s` in `/api/status`: how long it would take, in seconds (an
  estimate from this machine's own full-pass times where it has them), or null where it
  is refused for this session or this machine as it is: the session is open, has no
  values or cannot be loaded, the tuner refuses it, the BIOS changed, the CPU is
  undecided, no temperature can be read, the daemon cannot operate. While something
  passes (a test run, a power action or its countdown, tools still downloading) it
  keeps its value and the request is refused until that ended (`status` says what runs).
- 409 with the reason in `error` while anything runs: an open session (running,
  waiting, paused or quarantined: stop it first), a test run, the power-off countdown, a
  power action; also when the BIOS changed since the values were found (start a new
  session) and while the CPU is undecided.
- 412 when there is no session with values: none on this machine, one saved by another
  zencurve version, or one the tuner refuses (stopped before every core had a value,
  quarantined); also when the daemon cannot operate, the tools are not verified, or no
  temperature can be read, as for `start`.

## Test runs: POST /api/check, DELETE /api/check, GET /api/checks

The owner's own test: chosen cores at chosen offsets under a chosen load, outside any
tuning session ("Run a test" in the UI). The offsets are applied by the daemon at runtime,
so values meant for the BIOS can be tried without entering them there. The machine may
crash during one: that is a result, recorded on the next boot.

`POST /api/check` (signed):

```json
{ "cores": [0, 1, 2, 3, 4, 5, 6, 7],
  "co": { "0": -22, "1": -30, "3": -22 },
  "mode": "each",
  "keep_others": false,
  "workload": { "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" }, "shape": "sustained" },
  "minutes": 5,
  "power_plan": "high_performance",
  "coverage": "timed" }
```

- `cores`: the cores to load, each a core of this CPU, no duplicates; omitted or null:
  all cores.
- `co`: offsets within `smu.co_range`, any core; a core not listed keeps the value it had
  when the run started (`restore`). Omitted: `{}`.
- `mode` (default `each`): `each` = one chosen core at a time, in ascending order, every
  other core idle; `together` = every chosen core loaded at once, the others idle at their
  `co` values (as the BIOS would have them).
- `keep_others` (default false; `each` only): false = only the core under test carries
  its `co` value, every other core its `restore` value; true = every core carries its
  `co` value during every step.
- `workload`: `{ "kind": "stress", "spec": <stress spec as in test.workload>, "shape" }`
  with `backend` `mprime` | `y_cruncher` | `zencurve` (`mode` and `fft` only matter for
  `mprime`), and `shape` `sustained` (default) | `spectrum` (load bursts, then an idle
  watch; `each` only) | `transitions` (rapid load/idle); or `{ "kind": "memory" }`
  (stressapptest); or `{ "kind": "bench" }`: the tuner's single-core benchmark
  (zc-torture), each chosen core alone at its `co` value (positive values within
  `smu.co_range` too), its steps as long as the tuner's (`bench_single_core_seconds`,
  `seconds` of the step), always under `power_plan` `balanced` (as the stock benchmark
  ran); `together` is refused (400). Each step runs the tuner's test of that kind:
  `single` (+ `spectrum`) in `each`, `parallel` in `together`, `transitions` or `memory`
  in either, `bench` on one core.
  For `mprime` the spec may add `torture_minutes` (1-10, default 1): how long Prime95
  tests each FFT size before the next, and `fft_pin_k` (default null): one FFT size only,
  in K (`5600`), run for the whole step; it must lie in the `fft` preset's range
  (`GET /api/checks` `limits.fft_range_k`). Either on another backend, a value outside
  these bounds, and `fft_pin_k` with `coverage` `full_pass`: 400. Both are kept in the
  run's and every step's `workload`; a spec without them reads 1 and null.
- `minutes`: 1-120, per core in `each`, in all in `together`; not for `bench` (left out,
  stored as 0).
- `coverage` (default `timed`): `timed` = each step runs `minutes`; `full_pass` = each
  step runs until its tool went through its whole set of tests once (every FFT size of
  the Prime95 preset, every y-cruncher component test), at least `minutes`, and ends
  then. At most the longest of: `minutes`, 45 minutes (`limits.full_pass_cap_minutes`)
  times `torture_minutes`, and half again the pass's nominal length for that load where
  zencurve knows it; `/api/status` `test.full_pass_cap_s` gives the running step's.
  Only for `mprime` and `y_cruncher` under the `sustained` shape (400 otherwise). A step
  that reached its cap, or whose tool did not say how far it got, passes without a full
  pass, and `reason` says so (`Core 0 passed Prime95 AVX2 large for 45 min without
  finishing one full pass (7 FFT sizes): not every test of it ran.`, `…, but the tool did
  not say how much of its tests it ran: coverage unknown.`).
- `power_plan` (default `balanced`; the UI always sends it): what every step runs under.
  `high_performance` = Windows' High performance plan (every CPU held at its highest
  performance state, turbo included): for each step's length every CPU's cpufreq
  governor is `performance` (EPP 0) and its lowest clock (`scaling_min_freq`) is its
  highest (`cpuinfo_max_freq`), system-wide as on Windows, so light work runs at the top
  clock at once instead of ramping up (since Linux 6.13 the `performance` governor alone
  leaves the lowest clock at the base clock). Both are read back; a step whose plan
  cannot be set on every CPU does not run (`error`); both come back after the step,
  however it ends, and a daemon start puts back what a daemon that died left behind.
  `balanced` = the boot's own policy, untouched. Frequency limits apply under both (a
  limit below the lowest clock brings that down to it). Each step's start logs one line
  in the daemon's journal: `Power plan: high performance (governor performance, EPP
  performance, lowest clock 5791 MHz) on 16 CPUs.`, and under `high_performance`, when
  the `msr` module is loaded, the CPPC request of each core's first CPU as proof:
  `CPPC request: core 0 (CPU 0) min 196 max 196 desired 0 EPP 0; …`.
- 200 `{ "id": n }`; 400 with the sentence in `error` for a body that breaks these rules;
  409 while a tuning session is running, waiting, paused or quarantined (a completed or
  stopped one is fine), while a run is under way, during the power-off countdown or a
  power action, and while the CPU is undecided; 412 when the daemon cannot operate, the
  tools are not verified or no temperature can be read.
- Before the first offset is written, every core's value is read (`restore`) and the run
  is on record as running in this boot. After the run (passed, failed, stopped, any
  error) every core has its `restore` value again; after a crash the reboot did that,
  and the next start records the crash.
- While a run is under way every session command (`/api/session/*`, `POST /api/machine`)
  answers 409 `A test run is under way: stop it first.`

**Recheck** (`POST /api/check` with `{ "preset": "recheck" }`, optionally `"co": {
"<core>": offset }`): the daemon builds the run. The offsets are the values
`/api/results` shows for this machine's newest session at its own margin (`co`
overrides the cores it names, and may add cores); 409 `There is no completed session
with values to recheck: …` when that session is not complete or has no values. The run
is `each` with `keep_others` false and `preset` `"recheck"`, every step under
`power_plan` `high_performance` (the body may name another `power_plan`); its steps, each
with its own `workload`, `minutes` and `role`:
1. `role` `full_pass`: every core with a value alone at it under Prime95 AVX2, large FFT,
   sustained, until one full pass (at least 5 minutes, at most
   `presets.recheck.full_pass_cap_minutes`, 45 or more), every other core idle
   at its value (`keep_others` true for these steps; a core without a value at its
   `restore` value): the load that tuning does not run;
2. `role` `alone`: every core with a value alone at it, zencurve's own load, 5 minutes,
   the others at their `restore` values; both stages are planned at the start;
3. once those ended: if no step of either failed and at least one `alone` passed (a core
   that ended `error` blocks nothing), one `pair` step: the preferred pair together
   (the cores that share the best `rating`, else the best two; the step's `cores` names
   them), zencurve, 10 minutes, under `high_performance` whatever the run's plan (where
   Windows puts light work first; left out without ratings or when the pair is every
   core of the run), then one `together` step (all those cores at once, zencurve, 20
   minutes); else one `control` step per core that failed `alone` (not one that could not
   run, and not one a `full_pass` step failed already, loaded or idle): that core alone
   at the same value under Prime95 AVX2, small FFT, sustained, 5 minutes; if every one
   ended `error`, nothing is added. A crash ends the run as always.
The `reason` of a recheck names each core that failed its full pass and how far it got
(`Core 7 failed under Prime95 AVX2 large after 6 min 38 s at FFT 5600K.`; a core idle
at its value that failed during another core's step: `Core 0 failed while core 1 ran
Prime95 AVX2 large, after 2 min 5 s.`), each core that failed alone with what its
control did: `Core 3 failed under zencurve's load after 2 min 10 s; under Prime95 at the
same value (-22) it passed 5 min.` (`…; under Prime95 at the same value (-22) it failed
too, after 40 s.`), and each full pass that was not one (see `coverage`).
`GET /api/checks` carries the lengths as `"presets": { "recheck": { "full_pass_minutes":
5, "full_pass_cap_minutes": 45, "alone_minutes": 5, "pair_minutes": 10,
"together_minutes": 20, "control_minutes": 5 }, "curve_shaper": { "phase_seconds": 16,
"offset": 10 } }`.

`DELETE /api/check` (signed) → 200 `{}` once the run has stopped and every core has its
value back; 409 when no run is under way. The run ends `stopped` with `reason`
`Stopped by the owner.`, its running step `stopped`, later steps `not_run`.
`POST /api/power` stops a run the same way first (`Stopped for the reboot requested from
a paired device.`), and so does a stalled fan header (its sentence) or the daemon
stopping.

`GET /api/checks?limit=20` (open; 1-100): `{ "current": { "<core>": offset } | null,
"checks": [ <run>, … ], "presets": { … }, "limits": { … } }`:
`current` is what every core holds right now (null when it cannot be read; read from the
CPU at most once a second, requests meanwhile get that reading), `checks` this
machine's runs, newest first. `limits`:

```json
{ "full_pass_cap_minutes": 45,
  "torture_minutes": { "min": 1, "max": 10 },
  "fft_range_k": { "smallest": [4, 21], "small": [36, 248], "large": [426, 8192], "huge": [8960, 65536],
                   "all": [4, 65536], "moderate": [1344, 4096], "heavy": [4, 1344], "heavy_short": [4, 160] },
  "fft_sizes_seen": { "avx2/large": ["448K", "512K", "…", "5600K", "…", "8M"] },
  "pass_minutes": { "avx2/large": { "nominal_minutes": 30.0, "cap_minutes": 45 },
                    "avx/huge": { "nominal_minutes": null, "cap_minutes": 45 },
                    "y_cruncher/avx2": { "nominal_minutes": 4.0, "cap_minutes": 45 } } }
```

`full_pass_cap_minutes`: a `full_pass` step's cap per minute per FFT size (see
`coverage`). `pass_minutes`: for every Prime95 instruction set and preset
(`"<mode>/<fft>"`) and for y-cruncher per instruction set (`"y_cruncher/<mode>"`), at one
minute per FFT size: `nominal_minutes`, how long one full pass takes on one core
(measured on a 7700X; null when unknown), and `cap_minutes`, the most a `full_pass` step
of that load runs. For Prime95 both grow with `torture_minutes`: a step runs at most
`max(minutes, cap_minutes × torture_minutes)`. `fft_range_k`: each preset's FFT sizes,
in K, for `fft_pin_k`.
`fft_sizes_seen`: per `"<mode>/<fft>"`, the FFT sizes Prime95 went through on this
machine in its test runs, as it reported them (`K`, or `M` = 1024 K), from the newest
full pass, else the longest list; empty when none. Which sizes a preset has depends on
the CPU's FFT code, so this is the list to choose one size from.

```json
{
  "id": 4, "machine": 2,
  "cores": [0, 3, 6, 7], "co": { "0": -22, "3": -22, "6": -2, "7": -29 },
  "mode": "each", "keep_others": false,
  "workload": { "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" }, "shape": "sustained" },
  "minutes": 5, "power_plan": "balanced", "preset": null, "coverage": "timed",
  "restore": { "0": 0, "1": 0, "2": 0, "3": 0, "4": 0, "5": 0, "6": 0, "7": 0 },
  "state": "crashed",
  "reason": "The machine crashed 9 minutes into the check, core 6 under test. The crashed boot logged a machine check on core 6.",
  "started_at": 1765750000000, "ended_at": 1765750800000, "curve_shaper": null,
  "steps": [
    { "core": 0, "workload": { "kind": "stress", "spec": { "backend": "zencurve", "mode": "avx2", "fft": "small" }, "shape": "sustained" }, "minutes": 5, "role": null, "power_plan": "balanced",
      "state": "passed", "started_at": 1765750000000, "ended_at": 1765750300000, "ran_s": 300.0, "failed_cores": [], "message": null },
    { "core": 3, "state": "failed", "started_at": 1765750300000, "ended_at": 1765750432000, "ran_s": 132.0, "failed_cores": [3], "message": "zc-torture: wrong result on CPU 3 (pattern chatter)", "fail_class": { "kind": "computation" } },
    { "core": 6, "state": "crashed", "started_at": 1765750432000, "ended_at": null, "ran_s": 115.0, "failed_cores": [6], "message": null },
    { "core": 7, "state": "not_run", "started_at": null, "ended_at": null, "ran_s": null, "failed_cores": [], "message": null }
  ]
}
```

- `cores` … `power_plan`: as asked for, defaults filled in (a "run again" posts these
  seven back; a recheck's again is `{ "preset": "recheck", "co": <its co> }`); runs
  stored before `power_plan` existed read `balanced`, which is how they ran. `preset`:
  `"recheck"`, `"curve_shaper"` (its again: `{ "preset": "curve_shaper" }`) or null.
  `coverage`: as asked for; runs stored before it existed read `timed`.
  `restore`: every core's value when the run started, and again after it.
- `state`: `running` | `passed` (every step passed) | `failed` (a step failed, none ended
  worse; `each` goes on with the next core) | `crashed` (the machine went down during it,
  recorded on the next boot) | `stopped` | `error` (a step could not run or was cut short:
  the tool did not start, a problem of the test apparatus, a thermal stop; `each` goes on
  with the next core). A machine check during a load that otherwise passed is a failure.
- `reason`: null for `running` and `passed` (a Curve Shaper check that passed: its
  result); otherwise sentences: why it stopped, which
  cores failed (`Core 3 failed.`), which could not be tested and why, or for a crash
  `The machine crashed N minutes into the check, core c under test.` (`cores 0-7` in
  `together`) and what the machine checks of the crashed boot name. "N minutes" counts to
  the run's last sign of life (it says so every 30 s).
- `ended_at`: null while it runs; for `crashed` when the next start recorded it.
- `curve_shaper`: a Curve Shaper check run's own result once it came to a verdict, in
  the shape of `/api/system` `curve_shaper.check` (`refused` included, its volts null);
  null for any other run and for one that came to none (stopped, an error, a crash).
- `steps`: one per chosen core in `each`, one with `core` null in `together` (a recheck:
  see above; `cores`: the cores a step loads together when they are not the run's, the
  `pair` step's, else null). Every step has its `workload` and `minutes` (`minutes` null and `seconds`
  set for a benchmark step and the Curve Shaper check's); `role` is null outside a
  preset (`full_pass` | `alone` | `pair` | `together` | `control` in a recheck,
  `baseline` | `reference` | `shaper` in the Curve Shaper check); `power_plan` is the
  plan it runs (ran) under. `keep_others`: the step's own choice when it differs from the
  run's (true for a recheck's `full_pass` steps), else null. `coverage_goal`: `timed` |
  `full_pass` (`minutes` is then the least it runs); `coverage`: what the tool reported,
  as `coverage` of a session's test row, null until the step ended and when it did not
  say.
  A benchmark step that passed adds `score` (verified work per second), `effective_mhz`
  and `package_w`, and, when this machine has a stock benchmark of that core (its stock
  check, `machine.stock_check`), `delta_mhz` (effective clock minus stock) and
  `delta_pct` (that in percent of stock); a Curve Shaper check step that passed adds
  `vcore_v`. These are null otherwise. `state`:
  `pending` | `running` | `passed` | `failed` | `crashed` | `stopped` | `error` |
  `not_run`. `ran_s`: seconds the step ran, on the daemon's clock (a crash: up to the
  run's last sign of life, so within 30 s), null before it started. `failed_cores`: the
  cores the tool blamed (none when it could not tell), for a crash the core under test
  (`each`) or none (`together`). `message`: the tool's words for `failed`, the sentence
  for `error`, else null. `fail_class`: what kind of failure a `failed` step was, else
  null (also for steps stored before it was kept): `{ "kind": "computation" }` (a wrong
  result), `{ "kind": "crashed", "signal": 11 }` (the tool died by a signal), `{ "kind":
  "mce", "corrected": false }` (a machine check; it names its core itself), `{ "kind":
  "exited", "code": 3 }` (the tool exited without saying why).
- A run's log lines carry `session: null`, except the Curve Shaper check that runs as
  part of a session's start: its lines are that session's.

## POST /api/session/cores/{core} (signed)

Body `{ "action": "exclude" }`, `{ "action": "include" }` or `{ "action": "retest",
"from": -20 }` → 200 `{}`. 404 unknown core; 409 unless the session is running, waiting or
paused; 409 for the action's own preconditions (below); 400 for `from` outside the range
between the session's `max_offset` and the core's `baseline`.

- `exclude`: the core leaves the session: phase `excluded`, offset back to `baseline`,
  `best` cleared, never the core under test again. In all-core stages it is still stressed,
  at `baseline`. 409 if it is the last core that is not excluded.
- `include`: an excluded core returns as `not_started`. 409 if it is not excluded.
- `retest`: the core's search starts again at `from`; `best` is cleared, crash and thermal
  counters stay, `tested_s` starts again at 0 (a fresh search time budget). 409 if it is
  excluded.
- If the core is part of the running test, that test is cancelled and re-planned, as on
  pause and resume. Every action makes the results provisional again (I9): a full clean
  validation pass is owed.
- One log line names the action.

## POST /api/session/options (signed)

Body `{ "poweroff_when_done": true|false }` → 200 `{ "poweroff_when_done": <bool> }`; 409
unless a session is running, waiting, paused or in the power-off grace below. Stored with
the session, survives crashes and reboots, shown as `session.poweroff_when_done`.

When that session reaches `complete` with the option set, the daemon shows `daemon.state`
`complete` with `wait: { "reason": "Powering off.", "until_at": <now + 60 s> }` and then
powers off as
`POST /api/power` does. Setting the option to false during the 60 s cancels it. Nothing
but `complete` triggers it: a paused, quarantined, stopped or failed session needs the
user, so the machine stays on.

## POST /api/power (signed)

Body `{ "action": "reboot" | "poweroff" | "firmware" }` → 202 `{}`, then, in this order:
1. a running or waiting session is paused with the reason `<Reboot|Power-off|Restart into
   BIOS> requested from a paired device.` (running test cancelled, offsets reverted). It
   stays paused after the next boot: no automatic resume.
2. the store is flushed.
3. a present supervisor must confirm `DISARM`. If it does not, nothing more happens and
   the log says why (an armed supervisor would power the PC back on).
4. `systemctl --no-block reboot|poweroff`; for `firmware` (restart into BIOS)
   `systemctl --no-block reboot --firmware-setup`: the PC restarts straight into its
   BIOS setup.

`firmware` answers 409 `This PC's firmware cannot be asked to open its setup at the next
start.` when `/api/system` says `firmware_setup` false. The local socket (the console)
takes the same actions.
409 while `daemon.state` is `starting` or while a power action is already under way;
`start` and `resume` answer 409 during a power action too. It also works when the daemon
runs without its store (`error` state after a store failure): there is no session to
pause then, and steps 3 and 4 still run, so the machine can be rebooted from the UI. With
`--simulate` steps 1-3 run and step 4 only writes the log line `Simulated <reboot|power-off|restart into BIOS>.`.
Every line of the event log is a sentence: capital letter, full stop.

## GET /api/fans, PUT /api/fans, POST /api/fans/{id}/identify, POST /api/fans/access

Fan and pump headers of the board's Super I/O chip, through the kernel's hwmon interface
(DESIGN.md I10). GET is open:

```json
{
  "available": true,
  "reason": null,
  "access": { "needed": false, "allowed": false, "active": false },
  "sensors": [
    { "id": "cpu", "label": "CPU (Tctl)", "temp_c": 61.2 },
    { "id": "nct6799-temp2", "label": "CPUTIN", "temp_c": 38.0 }
  ],
  "headers": [
    {
      "id": "nct6799-pwm2",
      "chip": "nct6799",
      "label": null,
      "name": "Pump",
      "rpm": 2890,
      "duty_pct": 71,
      "target_pct": 71,
      "controllable": true,
      "reason": null,
      "mode": "curve",
      "fixed_pct": null,
      "curve": {
        "sources": ["cpu"],
        "points": [[60, 50], [100, 100]],
        "hysteresis_c": 3,
        "ramp_pct_per_s": 8
      },
      "failsafe": false,
      "stalled": false
    }
  ]
}
```

- `available` false with `reason` when no supported chip driver bound (unknown chip, or
  the firmware reserves the chip's I/O ports); `headers` is then empty. `sensors` is
  listed either way.
- `access`: on many boards the firmware (ACPI) reserves the Super I/O chip's ports and the
  kernel then refuses the driver. `needed`: that happened on this boot. `allowed`: the
  owner switched on the kernel option `acpi_enforce_resources=lax` for the next boots.
  `active`: this boot runs with it. The option lets the driver use ports the firmware
  also uses, so it is off until the owner asks for it; boards the kernel knows a safe
  access path for (most ASUS boards) do not need it.
- `sensors`: every temperature the kernel exposes (CPU, board, memory modules, drives),
  with its live value (`temp_c` null if unreadable). `cpu` is always the temperature the
  tuner itself uses; other ids are `<chip>[-<instance>]-temp<n>` and stable across boots.
  No GPU: its driver is not loaded in this image.
- `id`: `<chip>-pwm<n>`, stable across boots on one board. `label`: the driver's name for
  the header, usually null. `name`: given by the owner, at most 24 characters, same
  character rules as device names.
- `rpm` null without a tachometer signal. `duty_pct`: what the header is driven at now
  (0-100, read back), null if unreadable. `target_pct`: what the setting asks for right
  now, before the ramp limit; null in `bios` mode.
- `controllable` false with `reason` when the header has no writable control, or when a
  write did not read back (a `bios` header is never written, not even to probe it).
- `mode`: `bios` (never written) | `fixed` (`fixed_pct` 20-100) | `curve`.
- `curve`: the hottest readable sensor of `sources` (1-4 ids) is mapped through `points`
  (2-8 pairs `[temp_c, duty_pct]`, temperatures 0-120 and strictly rising, duties 0-100
  and not falling), linear between points, flat outside them. The duty rises at once and
  falls only after the temperature dropped `hysteresis_c` (0-10, default 3) below where
  it last rose. Changes are limited to `ramp_pct_per_s` (1-100, default 8). A header that
  is or may be a pump (its `label` or `name` says pump or AIO, or it ever had a speed
  under zencurve's control) never gets less than 20 % from its curve: a curve that asks
  for less drives it at 20 % (`target_pct` 20).
- `failsafe`: no sensor of the curve was readable for 10 s, so the header runs at 100 %
  until one is; one log line when it starts and when it ends.
- `stalled`: a `fixed` or `curve` header that was commanded to 20 % or more for 10 s, had
  a speed above 0 since zencurve took it over, and has read 0 or nothing for those 10 s.
  With a session running or waiting this pauses it with the reason `<Name> stopped (0 RPM
  for 10 s at <n> %).` for a header the owner named (first letter capitalised), `Fan
  header <id> stopped (0 RPM for 10 s at <n> %).` otherwise; the flag clears on resume or
  on the next PUT.

Settings apply for as long as the daemon runs, session or not (I10).

PUT (signed): `{ "headers": { "<id>": { "mode": "bios" | "fixed" | "curve", "fixed_pct":
100, "curve": { ... }, "name": "Pump" } } }` → 200 with the GET body. Headers not named
keep their setting; `name` null clears it; `hysteresis_c` and `ramp_pct_per_s` may be
omitted. Any field left out of a header's object keeps its value, so `{ "name": "Pump" }`
or `{ "mode": "fixed" }` alone are valid (the stored `fixed_pct` and `curve` survive a
mode change). 400 `{ "error": "invalid fan settings", "errors": [ { "header": "<id>",
"field": "curve.points" | "curve.points.<i>" | "curve.sources" | "curve.sources.<i>" |
"curve.hysteresis_c" | "curve.ramp_pct_per_s" | "fixed_pct" | "mode" | "name" | null,
"message": "..." } ] }` (`<i>` is the 0-based entry the message is about; `message` is a
sentence that does not repeat the key) for an unknown header or
sensor id, a mode other than `bios` on a header that is not controllable, or values
outside the ranges above; 412 when not `available` or when the daemon runs without its
store (no machine profile). Takes effect at once. Stored in this machine's profile
(`/var/lib/zencurve/machines/<key>/fans.json`); on another machine every header starts
as `bios`.

`POST /api/fans/{id}/identify` (signed) → 202 `{}`: the header runs at 100 % for 8 s and
returns to what it was doing. 400 unknown id or not controllable; 409 while that header
is already being identified.

`POST /api/fans/access` (signed) `{ "allow": true|false }` → 200 with the `access`
object. It adds or removes a kernel command line add-on on the stick's EFI partition and
takes effect at the next boot (`allowed` differs from `active` until then). 412 with the
reason if the EFI partition cannot be written.

The modes the BIOS left the headers in are saved under `/run/zencurve/` before the first
write. `zencurved release-fans` restores them from that file alone; the unit runs it as
`ExecStopPost`, so the BIOS has the fans back whenever the daemon is not running.

## Static files

Everything else is the embedded web UI: `/` serves `index.html`; `.js` as
`text/javascript` (ES modules), `.css` as `text/css`, `.svg` as `image/svg+xml`, `.png` as
`image/png`, `.woff2` as `font/woff2`, `.webmanifest` as `application/manifest+json`.
`/manifest.webmanifest` and the icons make a home-screen shortcut; there is no service
worker (it needs HTTPS). `.txt` is served as `text/plain`: the embedded font's licence
text ships next to it. `.wasm` is served as `application/wasm` (the QR reader). A
home-screen app on iOS has storage separate from Safari and is paired on its own.
