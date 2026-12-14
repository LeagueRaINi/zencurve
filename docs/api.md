# zencurved HTTP API

Served by `zencurved` on port 80, together with the web UI (static files from `web/`,
embedded in the binary). JSON everywhere; times are Unix milliseconds (`*_at`), durations
are seconds (`*_s`, numbers). Core numbers are BIOS core numbers (DESIGN.md I1). Maps keyed
by core use the core number as a string key (JSON objects).

## Auth

Reads are open on the LAN. Control endpoints (`PUT /api/config`, `POST /api/session/*`)
require `Authorization: Bearer <token>`. The token is shown on the machine's console
(tty1) and stored in `/var/lib/zencurve/token`. Missing/wrong token: `401
{"error": "token required"}`.

Errors are `{"error": "<human readable>"}` with 400 (bad input), 401, 404, 409 (state does
not allow it), 412 (precondition: tools missing, unsupported hardware), 413 (body over
64 KiB), 500. The token is checked before a body is read.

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
    "validation_dirty": false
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
    "core_mhz": { "0": 5450.0, "1": 5400.0 }
  },
  "tools": [
    { "name": "mprime", "version": "30.19b20", "state": "verified", "progress": null, "error": null },
    { "name": "y-cruncher", "version": "0.8.7.9547", "state": "downloading", "progress": 0.42, "error": null },
    { "name": "stressapptest", "version": "system", "state": "verified", "progress": null, "error": null }
  ],
  "supervisor": { "present": false, "armed": false, "last": null },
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
  `backoff_confirming` | `hardening_t1` | `hardening_t2` | `hardened`. `best` may be null.
  `provisional` stays true until the session completes all validation (I9).
- `telemetry` fields may be null (sensor missing).
- `tools[].state`: `missing` | `downloading` (`progress` 0..1) | `verified` | `failed`
  (`error`).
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
`text` marks provisional values (`Core 0: -37 (provisional)`).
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
not fit this machine.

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
PUT (token): body `<TunerConfig>` → 200 `{ "config": ..., "warnings": [..] }` or 400
`{ "error": "invalid config", "errors": [..] }`. Applies to the NEXT session only.

## POST /api/session/start | pause | resume | stop

All need the token.
- `start`: body `{}` or `{ "config": <TunerConfig> }` → 200 `{ "session_id": n }`; 409 if
  a session is active (running/waiting/paused/quarantined); 412 if tools are not verified
  or the hardware is unsupported.
- `pause`: 200 `{}`; the running test is cancelled and re-planned on resume; 409 if
  nothing runs.
- `resume`: 200 `{}`; 409 unless paused or quarantined.
- `stop`: ends the session (status `stopped`, offsets back to stock); 409 if none.

## Static files

Everything else is the embedded web UI: `/` serves `index.html`; `.js` as
`text/javascript` (ES modules), `.css` as `text/css`, `.svg` as `image/svg+xml`.
