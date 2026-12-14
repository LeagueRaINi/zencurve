# Web UI dev mock

`mock_server.py` serves `web/` and fakes every endpoint of `docs/api.md` (SSE included)
against a simulated tuning session, so the dashboard can be developed and checked without
hardware or the daemon. Dev only: nothing in `web/dev/` is shipped or embedded.

Python 3.8+ standard library only, no install step.

```sh
python web/dev/mock_server.py            # http://127.0.0.1:8090/, control token: dev
python web/dev/mock_server.py --host 0.0.0.0   # reachable from a phone on the LAN
```

## What it simulates

From boot: `starting`, then `fetching_tools` (mprime and y-cruncher download with progress;
y-cruncher fails its checksum once and retries), then `idle`. **Start** runs a session:

1. **Preflight** at stock offsets (all-core memory, then all-core CPU stress).
2. **Search**, core by core: coarse and fine search, a thermal stop with a cooldown
   (`waiting`) on the first core, a system crash on the second core (the API goes dark for
   `--downtime` seconds like a reboot, then the daemon comes back `starting` and attributes
   the crash), a failed confirm with back-off on the third core, hardening tiers including
   a frequency-capped **curve** tier (`test.freq_cap_mhz` set).
3. **Validation** stages 1-7; stage 2 fails without attribution once, a **crash hunt**
   finds the core, backs it off and validation restarts (`validation_dirty`).
4. **Complete**: results are final (`provisional: false`). With `auto_validate` off the
   session finishes after the search without validation: `complete` state, every core
   still `provisional`, `/api/results` `complete: false`, the reason in `session.reason`.

Pause, resume and stop behave as `docs/api.md` describes (409/412 included). Every control
needs `Authorization: Bearer dev`; anything else gets `401 {"error": "token required"}`.
Config PUT validates like `TunerConfig::validate()` and reports unknown or wrong-typed
fields as warnings.

## Options

| Option | Default | Meaning |
|---|---|---|
| `--host`, `--port` | `127.0.0.1`, `8090` | Bind address (exclusive: a busy port fails instead of being shared) |
| `--cores N` | 8 | Core count (6, 8, 12, 16 and 96 get a matching CPU model) |
| `--speed X` | 20 | Simulated seconds per real second (test durations shrink accordingly) |
| `--seed N` | 7 | Hidden per-core limits |
| `--downtime S` | 6 | Seconds the API stays dark after a simulated crash |
| `--preflight-fail` | off | The first preflight fails: paused with a "fix RAM/EXPO first" reason |
| `--null-sensors` | off | Package power and Vcore are `null` |
| `--supervisor` | off | Report an ESP32 supervisor with a last action |
| `--simulate-flag` | off | Report `daemon.simulate: true` |
| `--chaos P` | 0 | Replace each field of status, log, results, system and session JSON with `null` or a wrong type with probability P; the UI must keep rendering without errors |
| `--verbose` | off | Log every request |

## Jumping to a state

`POST /dev/jump?to=<target>` (mock only, no token) resets the simulation and fast-forwards
to a state, which is handy for screenshots:

| Target | State |
|---|---|
| `boot` | Fresh boot: starting, then tool download |
| `fetching_tools` | Tools downloading |
| `idle` | Tools verified, no session |
| `preflight` | New session, preflight test running |
| `search` | Searching; two cores hardened, one in fine search |
| `backoff` | A core in back-off after a failed confirm |
| `waiting` | Thermal cooldown countdown |
| `curve` | Curve hardening tier (frequency cap set) |
| `validating` | Validation stage 4 of 7 |
| `hunting` | Crash hunt after a failed validation stage |
| `paused` | Paused by the tuner: preflight failed, "fix RAM/EXPO first" |
| `paused_owner` | Paused by the owner |
| `quarantined` | Quarantined with a reason |
| `complete` | Session complete, results final |
| `complete_unvalidated` | Session finished without validation (`auto_validate` off): values stay provisional |
| `error` | Daemon cannot operate (Secure Boot on) |
| `crash` | Crash the running test now (API dark for `--downtime` seconds) |

```sh
curl -X POST "http://127.0.0.1:8090/dev/jump?to=validating"
```
