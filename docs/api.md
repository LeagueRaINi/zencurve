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

16 characters of `ABCDEFGHIJKLMNOPQRSTUVWXYZ234567` (80 bits), shown as
`XXXX-XXXX-XXXX-XXXX`. Input is normalized: uppercase, `-` and whitespace removed. The
secret `S` is the 16 ASCII bytes of the normalized code. `pairing_id` = first 16 hex
chars of `SHA-256("zc-pair-id-v1\n" ‖ S)`.

- **Console code:** always one, shown on tty1 as text and as a QR of
  `http://<primary IPv4>/#pair=<code without dashes>`. A URL fragment is not sent to the
  server. It does not expire by time; it is replaced at daemon start and when used.
- **Add-device codes:** registered by a paired device (`POST /api/devices/pairing`), valid
  5 minutes, at most 4 pending.
- Every code is single use.

### POST /api/pair (open)

Request `{ "pairing_id", "client_nonce": <32 hex>, "name": "Pixel 8", "mac": <64 hex> }`.
`name`: 1-40 characters after trimming, no control characters.
`mac` = `HMAC-SHA256(S, "zc-pair-v1\n" ‖ pairing_id ‖ "\n" ‖ client_nonce ‖ "\n" ‖ name)`.

Response 200 `{ "device_id": <16 hex>, "server_nonce": <32 hex>, "confirm": <64 hex> }`.
- Device key `K` (32 bytes) =
  `HMAC-SHA256(S, "zc-device-key-v1\n" ‖ client_nonce ‖ "\n" ‖ server_nonce)`.
- `confirm` = `HMAC-SHA256(K, "zc-pair-confirm-v1\n" ‖ device_id)`. The client verifies
  it, stores `device_id` and `K`, and removes the fragment from the address bar.

Errors: 400 for a malformed `name` or `client_nonce`; 403
`{"error":"pairing code not valid","code":"bad_pairing"}` for an unknown,
used or expired code and for a wrong `mac` (same answer); 409 `device_limit` (16 devices);
429 `rate_limited` with `Retry-After` (10 attempts per minute, all clients together).

### Signed requests

`Authorization: ZC1 <device_id>:<counter>:<sig>`

`sig` = `HMAC-SHA256(K, "zc1\n" ‖ METHOD ‖ "\n" ‖ target ‖ "\n" ‖ counter ‖ "\n" ‖
hex(SHA-256(body)))`. `METHOD` is uppercase, `target` is the path plus `?query` exactly as
sent, `counter` is a decimal integer (1 to 2^53-1, no leading zeros), `body` the raw bytes
(empty for none).

The counter must be greater than the device's last accepted one. Clients send
`max(last sent + 1, Date.now())`. The server, in this order:
1. unknown or revoked `device_id`: 401 `"code":"unpaired"` (the UI forgets its key);
2. `counter` not greater than the last accepted: 401 `"code":"stale_counter"` with
   `"last_counter": n` (the UI retries once with `n + 1`);
3. reads the body (over 64 KiB: 413), checks `sig` in constant time: mismatch 401
   `"code":"bad_signature"`;
4. stores the counter durably (`devices.json` replaced atomically and fsynced) and only
   then acts. A failed check never moves the counter.

Steps 1 and 2 happen before a body is read. A malformed or missing header is 401
`"code":"unpaired"`.

Test vector (code `K7QF-2M5X-PD4T-HW3A`):

| Value | Hex |
|---|---|
| `pairing_id` | `5e8bf8b78833d93a` |
| `client_nonce` | `000102030405060708090a0b0c0d0e0f` |
| `name` | `Pixel 8` |
| `mac` | `30782dbea6e36efc2bce35385f80e445aa19813637721b1a32821d2d00ac02b4` |
| `server_nonce` | `f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff` |
| `K` | `415c3ff6b9130981fc7f300f6ed0d73db9e4b8002c3e15830e07a5a0bbac8f64` |
| `confirm` for `device_id` `0123456789abcdef` | `0a0c5f8ddf019dfe0aca1f1a03a8e1f0a2ed5636efbd7b7da0e2ec406020c1ca` |
| `sig`: `POST /api/session/pause`, counter `1765750142500`, body `{}` | `1d399605642f134269d0ac56b20fd07e73c063b8db617ff0d328d3f34d5f8f3f` |
| `sig`: `GET /api/devices`, counter `1765750142501`, no body | `e9b65b6b0bb41bf8756428343f6158fde758df68fe26eeab8183e43c20ee98e8` |
| `wrapped` for new code `ZENC2URVE5PAIR7Q`, counter `1765750142502` | `7afb966d64ea837e0c89319869140ba3` |
| `sig`: `POST /api/devices/pairing`, that counter, body `{"wrapped":"7afb966d64ea837e0c89319869140ba3"}` | `fd892f4ab53bf8e3f5eeffaf16d7cdcd44eb6776e3452e6ea8bcee90ea3fff2a` |
| `pairing_id` of the new code | `dba6c23e32aad35e` |

### Devices (signed)

- `GET /api/devices` → `{ "devices": [ { "id", "name", "created_at", "last_seen_at":
  ms|null, "current": true|false } ], "max": 16 }`. `last_seen_at` moves on every accepted
  signed request.
- `PATCH /api/devices/{id}` `{ "name" }` → the device row.
- `DELETE /api/devices/{id}` → `{}`. Deleting the own id unpairs this browser.
- `POST /api/devices/pairing` `{ "wrapped": <32 hex> }` → `{ "pairing_id", "expires_at" }`.
  The paired browser draws a fresh code with `crypto.getRandomValues`, sends
  `wrapped` = code bytes XOR the first 16 bytes of
  `HMAC-SHA256(K, "zc-wrap-v1\n" ‖ counter)` (`counter` = this request's), and shows the
  code as QR and text to the new device. 400 if the unwrapped bytes are not a code; 409
  `"code":"too_many_codes"` with 4 codes pending.

### Errors

`{"error": "<human readable>", "code": "<machine readable>"}` (`code` only where named
here) with 400 (bad input), 401, 403, 404, 409 (state does not allow it), 412
(precondition: tools missing, unsupported hardware), 413 (body over 64 KiB), 429, 500,
503.

### Connection limits

At most 16 connections per client address (more are closed at accept), 96 in total; 32
event streams in total and 8 per address. A refused stream gets 503 with `Retry-After: 5`.
Requests that send no header within 10 s are dropped.

### Response headers

Every response: `Content-Security-Policy: default-src 'self'; img-src 'self' data:;
base-uri 'none'; form-action 'none'; frame-ancestors 'none'`, `X-Content-Type-Options:
nosniff`, `Referrer-Policy: no-referrer`. Static files: `Cache-Control: no-cache`. The UI
therefore has no inline scripts, no inline `style` attributes (CSSOM from scripts is
fine) and loads nothing from other origins.

## GET /api/status

```json
{
  "at": 1765750142500,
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
    "poweroff_when_done": false
  },
  "test": {
    "id": 120,
    "label": "validation stage 4: load/idle transitions, all cores",
    "workload": { "kind": "transitions", "spec": { "backend": "mprime", "mode": "sse", "fft": "small" } },
    "stressed": [0, 1, 2, 3, 4, 5, 6, 7],
    "co": { "0": -39, "1": -40, "2": -35, "3": -30, "4": -32, "5": -29, "6": -9, "7": -34 },
    "freq_cap_mhz": null,
    "started_at": 1765750100000,
    "duration_s": 300,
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
      "hardening_tier": null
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
  "watchdog": { "device": "sp5100-tco", "timeout_s": 20 }
}
```

- `at`: server time when this status was built. Clients count `wait.until_at` and test
  progress against it, not against their own clock (phone clocks drift; SSE carries no
  `Date` header).
- `daemon.state`: `starting` | `fetching_tools` | `idle` (no session) | `running` (a test
  runs) | `waiting` (cooldown, see `wait`) | `paused` | `quarantined` | `complete` |
  `error` (cannot operate; `reason` says why, e.g. unsupported CPU, Secure Boot on).
  `reason` is non-null for `paused`, `quarantined`, `error`.
- `session`: null when no session exists. It stays set after `stop` and after completion,
  until the next `start`. `status` / `status_reason`: as in `/api/sessions` (the stop or
  pause reason stays visible, I8). A session this build or machine cannot load (another
  machine's, another snapshot version) is shown stopped with its reason, `phase` null and
  no `cores`. `phase.kind`: `preflight` (system check at stock
  offsets before tuning: all-core memory + CPU stress; a failure pauses with a "fix
  RAM/EXPO first" reason) | `searching` | `validating` | `hunting` | `paused` |
  `quarantined` | `complete`. For `validating`, `stage` is the upstream stage number
  (1-7) and `of` the number of enabled stages, so `stage` can exceed `of` when stages are
  disabled; `index` is the 1-based position among the enabled stages.
- `test`: null unless a test runs. `workload.kind`: `single` (+ `spectrum` bool) |
  `parallel` | `transitions` | `memory` (+ `mb_per_core`) | `soak`; `spec` as shown
  (`backend`: `mprime` | `y_cruncher` | `stressapptest`; `mode`: `sse` | `avx` | `avx2` |
  `avx512`; `fft`: `smallest` | `small` | `large` | `huge` | `all` | `moderate` | `heavy` |
  `heavy_short`).
- `wait`: `{ "reason": "...", "until_at": ms }` during a cooldown, else null.
- `cores`: empty when `session` is null.
- `cores[].hardening_tier`: 0-based index into the session's `hardening_tiers` while the
  core hardens, else null. `hardening_t1`/`hardening_t2` alternate from tier to tier and
  do not number the tier.
- `cores[].phase`: `not_started` | `coarse_search` | `fine_search` | `settled` |
  `confirming` | `confirmed` | `failed_confirm` | `backoff_preconfirm` |
  `backoff_confirming` | `hardening_t1` | `hardening_t2` | `hardened` | `excluded` (taken
  out by the user: stays at `baseline`, is never the core under test, `best` null,
  `provisional` false). `best` may be null.
  `provisional` stays true until the session completes all validation (I9).
- `telemetry` fields may be null (sensor missing). `telemetry.fans`: every header that
  reports a speed above 0 or is set to `fixed`; empty when fan control is unavailable.
- `tools[].state`: `missing` | `downloading` (`progress` 0..1) | `verified` | `failed`
  (`error`).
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
  "complete": false,
  "margin": 2,
  "cores": [
    { "core": 0, "phase": "hardened", "validated": -39, "provisional": true, "recommended_bios": -37 },
    { "core": 1, "phase": "hardening_t2", "validated": null, "provisional": true, "recommended_bios": null }
  ],
  "text": "Core 0: -37\nCore 1: (not finished)\n..."
}
```

`validated` = best proven offset (null if none yet). `recommended_bios` = `validated` moved
`margin` counts toward 0, never crossing 0. `margin` 0-10, default 2. 404 if no session.
`text` marks provisional values (`Core 0: -37 (provisional)`) and excluded cores
(`Core 3: (excluded)`; `validated` and `recommended_bios` null).
`complete` is true only when the session completed AND no core is provisional. A session
can complete with provisional values (validation off, or a stage could not run): then
`/api/status` shows `session.phase.kind` `complete`, `cores[].provisional` true and the
reason in `session.reason`.

## GET /api/events?after=<id>&limit=<n>

`{ "events": [ <log line> ... ], "next_after": 812 }` — ascending ids, `limit` default 200,
max 1000.

`GET /api/events?tail=<n>` returns the newest `n` lines (ascending ids, max 1000);
`next_after` = the newest id.

## GET /api/sessions, GET /api/sessions/{id}

List: `{ "sessions": [ { "id", "created_at", "updated_at", "status", "status_reason",
"cpu_model", "bios_version", "cores_done", "cores_total" } ] }`, newest first. `status`:
`running` | `paused` | `quarantined` | `completed` | `stopped`; `status_reason` is set for
paused, quarantined and stopped.

Detail: the list fields plus `"cores": [ <status core row> ]` and `"tests": [ { "id",
"label", "verdict": "pass"|"fail"|"thermal"|"startup"|"apparatus"|"cancelled"|"crash"|
"interrupted", "cores": [..], "co": { ... }, "started_at", "ended_at", "message":
null|"..." } ]` (newest 200). `crash`: the machine died mid-test (recovered after the
reboot); `interrupted`: the daemon restarted mid-test without a reboot. Both have
`ended_at: null`. `cores_done`/`cores_total` are null when the session's saved state does
not fit this machine. `GET /api/sessions/{id}?core=<n>` limits `tests` to the newest 200
that stressed that core (the per-core offset history).

## GET /api/system

```json
{
  "cpu": {
    "model": "AMD Ryzen 7 7700X 8-Core Processor",
    "generation": "zen4",
    "cores": [ { "core": 0, "cpus": [0, 8], "ccd": 0, "ccx": 0, "max_mhz": 5450 } ],
    "x3d_ccds": []
  },
  "smu": { "version": "84.79.204", "co_range": [-50, 30] },
  "bios": { "vendor": "American Megatrends Inc.", "version": "3854", "date": "04/03/2026", "board": "ROG STRIX X670E-E GAMING WIFI" },
  "kernel": "6.17.0-zencurve",
  "boot_id": "7b79c162-a27d-4441-b7c9-a7465da34c5b",
  "network": { "hostname": "zencurve", "addresses": ["192.168.1.50"] }
}
```

Any field the daemon cannot determine is null.

## GET /api/config, PUT /api/config

GET: `{ "config": <TunerConfig>, "defaults": <TunerConfig> }`. TunerConfig is the
zc-tuner config serialized as JSON (snake_case field names; see `crates/zc-tuner/src/config.rs`).
PUT (signed): body `<TunerConfig>` → 200 `{ "config": ..., "warnings": [..] }` or 400
`{ "error": "invalid config", "errors": [..] }`. Applies to the NEXT session only.

## POST /api/session/start | pause | resume | stop

All signed.
- `start`: body `{}` or `{ "config": <TunerConfig> }` → 200 `{ "session_id": n }`; 409 if
  a session is active (running/waiting/paused/quarantined); 412 if tools are not verified
  or the hardware is unsupported.
- `pause`: 200 `{}`; the running test is cancelled and re-planned on resume; 409 if
  nothing runs.
- `resume`: 200 `{}`; 409 unless paused or quarantined.
- `stop`: ends the session (status `stopped`, offsets back to stock); 409 if none.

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
- One log line names the action and the device that sent it.

## POST /api/session/options (signed)

Body `{ "poweroff_when_done": true|false }` → 200 `{ "poweroff_when_done": <bool> }`; 409
unless a session is running, waiting, paused or in the power-off grace below. Stored with
the session, survives crashes and reboots, shown as `session.poweroff_when_done`.

When that session reaches `complete` with the option set, the daemon shows `wait:
{ "reason": "powering off", "until_at": <now + 60 s> }` and then powers off as
`POST /api/power` does. Setting the option to false during the 60 s cancels it. Nothing
but `complete` triggers it: a paused, quarantined, stopped or failed session needs the
user, so the machine stays on.

## POST /api/power (signed)

Body `{ "action": "reboot" | "poweroff" }` → 202 `{}`, then, in this order:
1. a running or waiting session is paused with the reason `<reboot|power-off> requested
   from <device name>` (running test cancelled, offsets reverted). It stays paused after
   the next boot: no automatic resume.
2. the store is flushed.
3. a present supervisor must confirm `DISARM`. If it does not, nothing more happens and
   the log says why (an armed supervisor would power the PC back on).
4. `systemctl --no-block reboot|poweroff`.

409 while `daemon.state` is `starting` or while a power action is already under way;
`start` and `resume` answer 409 during a power action too. 412 with the reason when the
daemon runs without its store (`error` state after a store failure). With `--simulate`
steps 1-3 run and step 4 only writes the log line `simulated <action>`.

## GET /api/fans, PUT /api/fans, POST /api/fans/{id}/identify

Fan and pump headers of the board's Super I/O chip, through the kernel's hwmon interface
(DESIGN.md I10). GET is open:

```json
{
  "available": true,
  "reason": null,
  "applied": true,
  "headers": [
    {
      "id": "nct6799-pwm2",
      "chip": "nct6799",
      "label": null,
      "name": "Pump",
      "rpm": 2890,
      "duty_pct": 100,
      "controllable": true,
      "reason": null,
      "mode": "fixed",
      "fixed_pct": 100,
      "stalled": false
    }
  ]
}
```

- `available` false with `reason` when no supported chip driver bound (unknown chip, or
  the firmware reserves the chip's I/O ports); `headers` is then empty.
- `applied`: fixed duties are being written right now (a session is running or waiting).
  Otherwise every header is in the mode the BIOS left it in, whatever its setting.
- `id`: `<chip>-pwm<n>`, stable across boots on one board. `label`: the driver's name for
  the header, usually null. `name`: given by the owner, at most 24 characters.
- `rpm` null without a tachometer signal. `duty_pct`: what the header is driven at now
  (0-100, read back), null if unreadable.
- `controllable` false with `reason` when the header has no writable control, or when a
  write for a fixed duty or an identify did not read back (a `bios` header is never
  written, not even to probe it).
- `mode`: `bios` (never written) | `fixed` (`fixed_pct` 20-100).
- `stalled`: a fixed header that had a speed above 0 since its duty was applied has read
  0 or nothing for 10 s. This pauses the session with the reason `<name or id> stopped
  (0 RPM for 10 s at <n> %)`; the flag clears on resume or on the next PUT.

PUT (signed): `{ "headers": { "<id>": { "mode": "bios" | "fixed", "fixed_pct": 100,
"name": "Pump" } } }` → 200 with the GET body. Headers not named keep their setting;
`name` null clears it. 400 for an unknown id, `fixed` on a header that is not
controllable, or `fixed_pct` outside 20-100; 412 when not `available`. Takes effect at
once when `applied`. Stored in `/var/lib/zencurve/fans.json` together with the machine id;
on another machine every header starts as `bios`.

`POST /api/fans/{id}/identify` (signed) → 202 `{}`: the header runs at 100 % for 8 s and
returns to what it was doing. 400 unknown id or not controllable; 409 while that header
is already being identified.

The modes the BIOS left the headers in are saved under `/run/zencurve/` before the first
write, so a restarted daemon still returns them to the true BIOS mode.

## Static files

Everything else is the embedded web UI: `/` serves `index.html`; `.js` as
`text/javascript` (ES modules), `.css` as `text/css`, `.svg` as `image/svg+xml`, `.png` as
`image/png`, `.woff2` as `font/woff2`, `.webmanifest` as `application/manifest+json`.
`/manifest.webmanifest` and the icons make a home-screen shortcut; there is no service
worker (it needs HTTPS).
