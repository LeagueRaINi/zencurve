#!/usr/bin/env python3
"""Dev-only mock of zencurved (not shipped).

Serves web/ and implements every endpoint of docs/api.md against a simulated session that
progresses over time: tool download (one checksum failure + retry), preflight at stock
offsets, coarse/fine search with a thermal stop, a system crash (the API goes dark like a
reboot), a failed confirm with back-off, hardening tiers including a frequency-capped
"curve" tier, validation stages 1-7 with a failing stage and a crash hunt, completion.
Pairing, request signatures, counters and device management are verified for real, with
the same derivations as docs/api.md. Python 3 standard library only. See README.md.
"""
from __future__ import annotations

import argparse
import copy
import hashlib
import hmac
import json
import math
import random
import re
import secrets
import socket
import sys
import threading
import time
import unicodedata
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

WEB = Path(__file__).resolve().parent.parent
TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".mjs": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".woff2": "font/woff2",
    ".webmanifest": "application/manifest+json",
    ".json": "application/json",
    ".txt": "text/plain; charset=utf-8",
    ".wasm": "application/wasm",
}
CSP = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
CODE_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
MAX_DEVICES, MAX_PENDING_CODES, CODE_TTL_S = 16, 4, 300
MAX_BODY = 64 * 1024
CODE_LEN = 20
CONSOLE_ROTATE_S, CONSOLE_GRACE_S = 300, 60
CLOCK_WINDOW_MS = 120_000
KEY_IDLE_DAYS = 30
AUTH_RE = re.compile(r"ZC1 ([0-9a-f]{16}):([1-9][0-9]{0,15}):([0-9a-f]{8}):([1-9][0-9]{0,15}):([0-9a-f]{64})")
BAD_NAME_CATEGORIES = {"Cc", "Cf", "Zl", "Zp", "Co", "Cn", "Cs"}
WHO = "a paired device"  # the log is open on the LAN: it never names a device


def new_code() -> str:
    return "".join(secrets.choice(CODE_ALPHABET) for _ in range(CODE_LEN))


def normalize_code(text: str):
    code = re.sub(r"[-\s]", "", text.upper())
    return code if re.fullmatch(r"[A-Z2-7]{%d}" % CODE_LEN, code) else None


def name_ok(name, limit=40) -> bool:
    return (isinstance(name, str) and name == name.strip() and 1 <= len(name) <= limit
            and not any(unicodedata.category(ch) in BAD_NAME_CATEGORIES for ch in name))


def pairing_id(code: str) -> str:
    return hashlib.sha256(b"zc-pair-id-v1\n" + code.encode()).hexdigest()[:16]


def mac(key: bytes, text: str) -> bytes:
    return hmac.new(key, text.encode(), hashlib.sha256).digest()


def now_ms() -> int:
    return int(time.time() * 1000)


def tier(backend, mode, fft, profile):
    return {"backend": backend, "stress_mode": mode, "fft_preset": fft, "profile": profile, "torture_minutes": 1}


def tier_spec(t):
    """A hardening tier's stress spec; Prime95's minutes on each FFT size where the tier sets more than 1."""
    spec = {"backend": t["backend"], "mode": t["stress_mode"], "fft": t["fft_preset"]}
    if t.get("torture_minutes", 1) != 1:
        spec["torture_minutes"] = t["torture_minutes"]
    return spec


# zc-tuner TunerConfig::default(), plus a "curve" hardening tier (frequency-capped tests).
DEFAULT_CONFIG = {
    "start_offset": 0, "coarse_step": 5, "fine_step": 1, "direction": -1,
    "allow_positive": True, "max_positive_offset": 10,
    "search_duration_seconds": 60, "confirm_duration_seconds": 300,
    "validate_duration_seconds": 300, "max_offset": -50, "max_confirm_retries": 2,
    "cores_to_test": None, "test_order": "sequential", "backend": "mprime",
    "stress_mode": "avx2", "fft_preset": "small", "stretch_threshold_pct": 3.0,
    "midpoint_jump_threshold": 3, "abort_on_consecutive_failures": 0,
    "apparatus_failure_streak": 12, "resume_crash_quarantine_threshold": 3,
    "hunt_slot_seconds": 60, "max_unattributed_crash_hunts": 2,
    "allow_missing_thermal_sensor": False, "max_temperature_c": 95.0,
    "over_temp_grace_seconds": 3.0, "over_temp_hard_margin_c": 8.0,
    "max_thermal_retries": 3, "thermal_cooldown_seconds": 5.0, "max_apparatus_retries": 3,
    "inherit_current": False, "auto_validate": True, "backoff_preconfirm_multiplier": 2.0,
    # round L: the load that failed core 7 of the owner's 7700X first, then CoreCycler's default (highest single-core boost);
    # every Prime95 and y-cruncher tier runs one full pass (at least 300 s, at most 45 min)
    "hardening_tiers": [
        tier("mprime", "avx2", "large", "sustained"),
        tier("mprime", "sse", "huge", "sustained"),
        tier("mprime", "sse", "small", "sustained"),
        tier("mprime", "sse", "large", "sustained"),
        tier("y_cruncher", "avx2", "small", "sustained"),
        tier("mprime", "sse", "small", "spectrum"),
        tier("mprime", "sse", "small", "curve"),
    ],
    "max_core_time_seconds": 7200, "crash_penalty_steps": 3, "validate_transitions": True,
    "validate_spectrum": True, "spectrum_slot_seconds": 60, "validate_memory": True,
    "validate_soak": True, "soak_duration_seconds": 1800,
    # the stock check (once per machine) and the benchmark stages, stock and tuned
    "preflight": True, "preflight_memory_seconds": 900, "preflight_cpu_seconds": 300,
    "benchmark": True, "bench_all_core_seconds": 60, "bench_single_core_seconds": 20, "bench_margin_steps": 3,
    # the settings format (zc-tuner CONFIG_VERSION): a config read is brought up to date and saved with this one
    "config_version": 2,
}
# The tiers the owner's session 1 ran with (before round L): the scripted sessions of /dev/jump reproduce it, timed 300 s
# slots included, so their Prime95 tests cover only part of a pass and Prime95 AVX2 large never ran.
SESSION1_TIERS = [
    tier("mprime", "sse", "small", "sustained"),
    tier("mprime", "sse", "large", "sustained"),
    tier("y_cruncher", "avx2", "small", "sustained"),
    tier("mprime", "sse", "small", "spectrum"),
    tier("mprime", "sse", "small", "curve"),
]
ENUMS = {
    "test_order": ["sequential", "round_robin", "weakest_first", "ccd_alternating", "ccd_round_robin"],
    "backend": ["mprime", "y_cruncher", "stressapptest", "zencurve"],
    "stress_mode": ["sse", "avx", "avx2", "avx512"],
    "fft_preset": ["smallest", "small", "large", "huge", "all", "moderate", "heavy", "heavy_short"],
    "profile": ["sustained", "spectrum", "curve"],
}
CPU_MODELS = {
    6: "AMD Ryzen 5 7600X 6-Core Processor",
    8: "AMD Ryzen 7 7700X 8-Core Processor",
    12: "AMD Ryzen 9 7900X 12-Core Processor",
    16: "AMD Ryzen 9 7950X 16-Core Processor",
    96: "AMD Ryzen Threadripper PRO 7995WX 96-Cores",
}
SPEC_NAMES = {"mprime": "mprime", "y_cruncher": "y-cruncher", "stressapptest": "stressapptest"}
# The single-core benchmark of a real 7700X (target/contract-round-g.md): per core the tuned
# offset, effective MHz and score at stock and tuned, package watts tuned. Cores 0-5 gain
# about 6.5 MHz per count; core 7 gains 46 MHz at -30 where about 195 were expected: it
# slows its own clock (stretches it) because its voltage is too low there. With 8 cores the
# mock's sessions end on exactly these offsets and numbers.
EVIDENCE = {
    0: (-23, 5548.9, 5698.6, 440991, 451092, 67.6),
    1: (-31, 5551.9, 5730.7, 441316, 454636, 63.9),
    2: (-30, 5525.0, 5713.2, 438618, 451735, 67.5),
    3: (-23, 5507.5, 5667.6, 436403, 446587, 71.1),
    4: (-28, 5499.7, 5689.9, 436880, 448400, 70.1),
    5: (-27, 5512.0, 5687.9, 436790, 451113, 70.5),
    6: (-3, 5499.8, 5525.0, 435318, 438607, 67.7),
    7: (-30, 5501.8, 5548.0, 437409, 439846, 48.9),
}
# The hidden stability limits that lead the scripted session (thermal stop, crash, failed
# confirm, weak curve points, crash hunt) to the validated offsets of that table, 2 counts deeper.
EVIDENCE_LIMITS = {0: -26, 1: -33, 2: -33, 3: -27, 4: -30, 5: -29, 6: -5, 7: -33}
# zc-tuner's first values for the relative clock check (one machine's evidence).
PERF_MIN_STEPS, PERF_MIN_EXPECTED_MHZ, PERF_SUSPECT_RATIO = 10, 60.0, 0.4
PERF_FASTER_PCT, PERF_EQUAL_PCT = 1.0, 0.5
# "Run a test" (target/round-h-api-draft.md): where each core stops being stable under bursty light load
# (zc-torture), which the sustained validation stages do not reproduce. At its limit or one count
# deeper a core computes a wrong result; two or more counts deeper the machine resets. With the
# sheet values, zencurve bursts on each core: core 3 fails, core 6 crashes; Prime95 passes everywhere.
BURST_LIMITS = {0: -24, 1: -32, 2: -31, 3: -22, 4: -29, 5: -28, 6: 0, 7: -31}
CHECK_SHAPES = {b: ("sustained", "spectrum", "transitions") for b in ("mprime", "y_cruncher", "zencurve")}
RUN_BUSY = "A test run is under way: stop it first."  # every session command while a test run is under way
# "Recheck these values" (POST /api/check {"preset": "recheck", "co": ...}): every core alone under zencurve's own
# load, then all together if no core failed, else a Prime95 control on each core that failed, at the same value.
# Round L: the recheck starts with Prime95 AVX2 large on each core alone until one full pass (at least 5, at most 45 min).
RECHECK = {"full_pass_minutes": 5, "full_pass_cap_minutes": 45, "alone_minutes": 5, "pair_minutes": 10, "together_minutes": 20, "control_minutes": 5}
P95_LARGE = {"kind": "stress", "spec": {"backend": "mprime", "mode": "avx2", "fft": "large"}, "shape": "sustained"}
# "One full pass" (zc-core Coverage::FullPass): a test runs until its workload has done every unit of its set once
# (every FFT size of the Prime95 preset, every component test of y-cruncher), at least its minutes, at most the cap.
FULL_PASS_CAP_MINUTES = 45
# Prime95's minutes on each FFT size in a test run (StressSpec `torture_minutes`), and the sizes `fft_pin_k` may pin, per
# FFT range (K)
TORTURE_MINUTES = {"min": 1, "max": 10}
FFT_RANGE_K = {"smallest": [4, 21], "small": [36, 248], "large": [426, 8192], "huge": [8960, 65536], "all": [4, 65536],
               "moderate": [1344, 4096], "heavy": [4, 1344], "heavy_short": [4, 160]}
# The units of a pass, in the order the mock's workers run them (not ascending: Prime95 does not either), and how long
# one pass takes one core (CoreCycler's 5900X figures). 5600K, where core 7 of the owner's 7700X failed, comes 10th.
FFT_UNITS = {
    "smallest": ["4K", "5K", "6K", "8K", "10K", "12K", "14K", "16K", "18K", "20K", "21K"],
    "small": ["36K", "40K", "48K", "56K", "64K", "72K", "80K", "96K", "112K", "128K", "144K", "160K", "192K", "224K", "240K", "248K"],
    "large": ["1792K", "2048K", "2304K", "2688K", "3072K", "3584K", "4096K", "4608K", "5120K", "5600K", "6144K", "6720K", "7168K",
              "7680K", "8000K", "8192K", "448K", "512K", "576K", "640K", "768K", "896K", "1024K", "1152K", "1344K", "1536K"],
    "huge": ["8960K", "10240K", "12288K", "14336K", "16384K", "20480K", "24576K", "28672K", "32768K", "40960K", "49152K", "65536K"],
}
YC_UNITS = ["BKT", "BBP", "SFT", "SFTv4", "SNT", "SVT", "FFT", "N32", "N64", "HNT", "VST", "C17"]
PASS_SECONDS = {"smallest": 600, "small": 1020, "large": 1200, "huge": 960, "y_cruncher": 720}


def pass_units(spec):
    """The units of one full pass of a stress spec, or None for a workload without a pass (zencurve, memory, soak, bench).
    One pinned FFT size runs that size the whole time: its one unit."""
    spec = spec or {}
    if spec.get("backend") == "y_cruncher":
        return YC_UNITS
    if spec.get("backend") == "mprime":
        if spec.get("fft_pin_k"):
            return [f"{spec['fft_pin_k']}K"]
        return FFT_UNITS.get(spec.get("fft"), FFT_UNITS["small"])
    return None


def pass_seconds(spec):
    """One full pass on one core; Prime95 stays `torture_minutes` on each size (1 by default)."""
    if spec.get("backend") == "y_cruncher":
        return PASS_SECONDS["y_cruncher"]
    if spec.get("fft_pin_k"):
        return 60 * (spec.get("torture_minutes") or 1)
    return PASS_SECONDS.get(spec.get("fft"), 1080) * (spec.get("torture_minutes") or 1)


def pass_minutes():
    """GET /api/checks `limits.pass_minutes`: per `<mode>/<preset>` (y-cruncher: `y_cruncher/<mode>`) how long one pass
    takes one core at 1 min per FFT size (null when unknown) and its cap: max(45 min, 1.5 × the pass)."""
    out = {}
    for mode in ENUMS["stress_mode"]:
        for fft in ENUMS["fft_preset"]:
            nominal = PASS_SECONDS[fft] / 60 if fft in PASS_SECONDS else None
            out[f"{mode}/{fft}"] = {"nominal_minutes": nominal, "cap_minutes": max(FULL_PASS_CAP_MINUTES, math.ceil(1.5 * nominal)) if nominal else FULL_PASS_CAP_MINUTES}
        out[f"y_cruncher/{mode}"] = {"nominal_minutes": PASS_SECONDS["y_cruncher"] / 60, "cap_minutes": FULL_PASS_CAP_MINUTES}
    return out


def mprime_knobs(spec):
    """", 3 min per FFT size" / " FFT size 5600K": the Prime95 knobs of a spec, as zc-tuner's labels say them."""
    if spec.get("fft_pin_k"):
        return f"FFT size {spec['fft_pin_k']}K"
    return f", {spec['torture_minutes']} min per FFT size" if (spec.get("torture_minutes") or 1) != 1 else ""


def coverage_report(spec, secs, fail_unit=None, failed=False):
    """What the runner reports (zc-core CoverageReport): the units done in order, whether one full pass finished, and the
    unit running at the end (for a failure: the unit that failed). None for a workload without a pass."""
    units = pass_units(spec)
    if units is None:
        return None
    n, per = len(units), pass_seconds(spec) / len(units)
    if fail_unit in units:
        return {"units_done": units[:units.index(fail_unit)], "full_pass": False, "last_unit": fail_unit}
    done = int((secs or 0) // per)
    if failed:  # failed in the unit it was running
        done = min(done, n - 1)
        return {"units_done": units[:done], "full_pass": False, "last_unit": units[done]}
    full = done >= n
    return {"units_done": list(units) if full else units[:done], "full_pass": full, "last_unit": units[min(done, n - 1)] if not full else units[-1]}


def workload_label(w):
    """A test's load in a few words, as zencurved writes `contradicted.workload_label`."""
    w = w or {}
    if w.get("kind") == "memory":
        return "memory test (stressapptest)"
    if w.get("kind") == "bench":
        return "benchmark"
    spec = w.get("spec") or {}
    if spec.get("backend") == "mprime":
        if spec.get("fft_pin_k"):
            return f"Prime95 {spec.get('mode', '').upper()} {mprime_knobs(spec)}"
        return f"Prime95 {spec.get('mode', '').upper()} {spec.get('fft', '').replace('_', ' ')}{mprime_knobs(spec)}"
    if spec.get("backend") == "y_cruncher":
        return "y-cruncher"
    return "zencurve bursts"


# The Curve Shaper check (docs/api.md): three steps of 16 s on the best-rated core, +10 in the reference and shaper steps.
SHAPER = {"phase_seconds": 16, "offset": 10}
SHAPER_LOAD = {"kind": "stress", "spec": {"backend": "mprime", "mode": "sse", "fft": "small"}, "shape": "sustained"}
# mean Vcore of each phase by what the simulated CPU does with the Curve Shaper (`--curve-shaper`)
SHAPER_VCORE = {"works": (1.212, 1.247, 1.243), "no_effect": (1.212, 1.247, 1.214),
                "unclear": (1.212, 1.247, 1.226), "unmeasurable": (1.212, 1.216, 1.213)}
# zencurved's SHAPER_REFUSED: the refused check's reason and the meaning of the verdict `refused`
SHAPER_REFUSED = ("This CPU's firmware refuses Curve Shaper changes at runtime, so zencurve cannot set or zero it here. Keep the Curve Shaper "
                  "on Auto in the BIOS (or keep the same values) while tuning and when entering the results.")
ZEN_LOAD = {"kind": "stress", "spec": {"backend": "zencurve", "mode": "avx2", "fft": "small"}, "shape": "sustained"}
P95_CONTROL = {"kind": "stress", "spec": {"backend": "mprime", "mode": "avx2", "fft": "small"}, "shape": "sustained"}
CHECK_FAIL = {"zencurve": "zc-torture: wrong result on CPU {c} (pattern chatter)",
              "mprime": "mprime: FATAL ERROR: Rounding was 0.4999999695, expected less than 0.4. Hardware failure detected running {u} FFT size (worker on CPU {c})",
              "y_cruncher": "y-cruncher: Redundancy check failed on CPU {c}",
              "memory": "stressapptest: miscompare on CPU {c}"}


def and_list(cores):
    """3; 3 and 6; 3, 5 and 6: as the daemon names failed cores in a sentence."""
    c = [str(x) for x in sorted(cores)]
    return c[0] if len(c) == 1 else f"{', '.join(c[:-1])} and {c[-1]}"


def signed(v):
    """An offset as the BIOS shows it: "+4" for a positive one (zencurved's `signed`)."""
    return f"+{v}" if v > 0 else str(v)


def cores_words(cores):
    """"core 3", "cores 0-2", "cores 0-2, 5 and 7" (zencurved's `cores_words`)."""
    runs = []
    for c in sorted(set(cores)):
        if runs and runs[-1][1] + 1 == c:
            runs[-1][1] = c
        else:
            runs.append([c, c])
    parts = [str(a) if a == b else f"{a}-{b}" for a, b in runs]
    noun = "core" if len(set(cores)) == 1 else "cores"
    return "no core" if not parts else f"{noun} {parts[0]}" if len(parts) == 1 else f"{noun} {', '.join(parts[:-1])} and {parts[-1]}"


def day_month(ms):
    """`18 Dec` (UTC), as zencurved writes the day in a capped value's note."""
    t = time.gmtime(ms / 1000)
    return f"{t.tm_mday} {('Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec')[t.tm_mon - 1]}"


def cap(failures, core, best, toward):
    """check.rs `cap`: `best`, a session's proven value of `core`, held against its machine's test-run failures that
    `caps` (a stability failure of a stress load charged to that core alone) as if the session had found them: one count
    short of the least aggressive such failure at or less aggressive than `best` (of equal ones the latest), with the note
    saying why. None: nothing caps it."""
    hits = [f for c, f in failures if c == core and f["caps"] and (best - f["offset"]) * toward >= 0]
    if not hits:
        return None
    f = min(hits, key=lambda f: (f["offset"] * toward, -f["at"]))
    return f["offset"] - toward, (f"Capped: failed at {signed(f['offset'])} in test run {f['run_id']} ({day_month(f['at'])}), "
                                  f"although this session passed {signed(best)}.")


def recommended_bios(validated, margin, baseline):
    """`validated` moved `margin` counts toward the core's `baseline`, never crossing it (zencurved's rule)."""
    return min(validated + margin, baseline) if validated < baseline else max(validated - margin, baseline)


def core_note(row, cfg):
    """zc-tuner's `core_note`: a positive value is more voltage than stock, or none was enough."""
    if row["phase"] == "excluded" or cfg["direction"] > 0:
        return None
    if row.get("positive_exhausted"):
        return f"Unstable even with {signed(row['baseline'])}, the most voltage positive offsets may give."
    if row["best"] is not None and row["best"] > 0:
        return "Needs more voltage than stock: unstable at 0."
    return None


def core_ranges(cores):
    """0-3, 6: as the tuner writes core lists in labels."""
    out, run = [], []
    for c in sorted(cores) + [None]:
        if run and c == run[-1] + 1:
            run.append(c)
            continue
        if run:
            out.append(str(run[0]) if len(run) == 1 else f"{run[0]}-{run[-1]}")
        run = [c]
    return ", ".join(out)


def spec_label(spec):
    """As zc-tuner writes it in labels: `SSE small FFT`, `AVX2 large FFT, 3 min per FFT size`, `AVX2 FFT size 5600K`."""
    if spec.get("fft_pin_k"):
        return f"{spec['mode'].upper()} {mprime_knobs(spec)}"
    return f"{spec['mode'].upper()} {spec['fft'].replace('_', ' ')} FFT{mprime_knobs(spec)}"


CHAOS_VALUES = (None, None, None, "garbage", -1, 1e308, [], {}, True, "", {"kind": 7}, [None, "x"])


def chaos(value, rng, p):
    """Randomly null or retype fields (--chaos): the UI must render anyway and never throw."""
    if isinstance(value, dict):
        return {k: (rng.choice(CHAOS_VALUES) if rng.random() < p else chaos(v, rng, p)) for k, v in value.items()}
    if isinstance(value, list):
        return [rng.choice(CHAOS_VALUES) if rng.random() < p else chaos(v, rng, p) for v in value]
    return value


def is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


def type_ok(key, value, default):
    """Lenient reader like TunerConfig::from_json: wrong-typed fields are dropped."""
    if key in ENUMS:
        return value in ENUMS[key]
    if key == "cores_to_test":
        return value is None or (isinstance(value, list) and all(is_int(c) and c >= 0 for c in value))
    if key == "hardening_tiers":
        return isinstance(value, list) and all(
            isinstance(t, dict)
            and t.get("backend") in ENUMS["backend"]
            and t.get("stress_mode") in ENUMS["stress_mode"]
            and t.get("fft_preset") in ENUMS["fft_preset"]
            and t.get("profile", "sustained") in ENUMS["profile"]
            for t in value)
    if isinstance(default, bool):
        return isinstance(value, bool)
    if isinstance(default, int):
        return is_int(value) and (key in ("start_offset", "max_offset", "direction", "coarse_step", "fine_step") or value >= 0)
    if isinstance(default, float):
        return isinstance(value, (int, float)) and not isinstance(value, bool)
    return False


def read_config(data):
    """Returns (config, warnings) or raises ValueError for a non-object body."""
    if not isinstance(data, dict):
        raise ValueError("config must be a JSON object")
    cfg, warnings = copy.deepcopy(DEFAULT_CONFIG), []
    for key, value in data.items():
        if key not in cfg:
            warnings.append({"field": None, "message": f"An unknown setting ({key}) was ignored."})
        elif not type_ok(key, value, DEFAULT_CONFIG[key]):
            warnings.append({"field": key, "message": "The value had the wrong type; the default was kept."})
        else:
            cfg[key] = value
    for t in cfg["hardening_tiers"]:
        t.setdefault("profile", "sustained")
    cfg["config_version"] = DEFAULT_CONFIG["config_version"]  # as TunerConfig::from_json: always this build's format
    return cfg, warnings


def validate(c):
    """Port of TunerConfig::validate(): `[{field, message}]`, the message a sentence without the key."""
    e = []
    err = lambda field, message: e.append({"field": field, "message": message})
    for i, t in enumerate(c["hardening_tiers"]):
        if t.get("profile") == "curve" and "points_pct" in t and (not t["points_pct"] or any(not 1 <= p <= 100 for p in t["points_pct"])):
            err(f"hardening_tiers.{i}.points_pct", "Must be a list of at least one value, each between 1 and 100.")
        tm = t.get("torture_minutes", 1)
        if not is_int(tm) or not 1 <= tm <= 60:
            err(f"hardening_tiers.{i}.torture_minutes", f"Must be a whole number of minutes from 1 to 60, not {tm}.")
    if c["direction"] not in (-1, 1):
        err("direction", f"Must be -1 or 1, not {c['direction']}.")
    if c["coarse_step"] < 1:
        err("coarse_step", f"Must be at least 1, not {c['coarse_step']}.")
    if c["fine_step"] < 1:
        err("fine_step", f"Must be at least 1, not {c['fine_step']}.")
    if c["fine_step"] > c["coarse_step"]:
        err("fine_step", f"Must not be larger than the coarse step ({c['coarse_step']}).")
    if c["cores_to_test"] is not None and not c["cores_to_test"]:
        err("cores_to_test", "Must name at least one core; leave it unset to test every core.")
    for k in ("search_duration_seconds", "confirm_duration_seconds", "validate_duration_seconds", "midpoint_jump_threshold",
              "preflight_memory_seconds", "preflight_cpu_seconds", "bench_all_core_seconds", "bench_single_core_seconds"):
        if c[k] < 1:
            err(k, "Must be at least 1.")
    if c["bench_margin_steps"] > 10:
        err("bench_margin_steps", f"Must be between 0 and 10, not {c['bench_margin_steps']}.")
    for k, lo, hi in (("crash_penalty_steps", 1, 10), ("max_positive_offset", 0, 30), ("resume_crash_quarantine_threshold", 1, 20),
                      ("hunt_slot_seconds", 30, 600), ("spectrum_slot_seconds", 30, 600),
                      ("soak_duration_seconds", 60, 14400), ("max_unattributed_crash_hunts", 1, 10),
                      ("max_core_time_seconds", 1800, 14400)):
        if not lo <= c[k] <= hi:
            err(k, f"Must be between {lo} and {hi}.")
    if c["apparatus_failure_streak"] > 100:
        err("apparatus_failure_streak", "Must be between 0 and 100 (0 switches it off).")
    if 0 < c["apparatus_failure_streak"] <= c["max_confirm_retries"]:
        err("apparatus_failure_streak", f"Must be larger than the number of confirmation retries ({c['max_confirm_retries']}), "
                                        "or ordinary retries would trip it; 0 switches it off.")
    if not 60 <= c["max_temperature_c"] <= 110:
        err("max_temperature_c", f"Must be between 60 and 110, not {c['max_temperature_c']:g}.")
    for k in ("over_temp_grace_seconds", "over_temp_hard_margin_c", "thermal_cooldown_seconds", "stretch_threshold_pct"):
        if c[k] < 0:
            err(k, "Must be 0 or more.")
    if c["backoff_preconfirm_multiplier"] <= 0:
        err("backoff_preconfirm_multiplier", "Must be more than 0.")
    for k in ("start_offset", "max_offset"):
        if abs(c[k]) > 100:
            err(k, "Must lie within -100 and 100.")
    return e


class ApiError(Exception):
    def __init__(self, code, message, extra=None, headers=None):
        super().__init__(message)
        self.code, self.body, self.headers = code, {"error": message, **(extra or {})}, headers or {}


class Replan(Exception):
    """A core action changed the plan: the tuner script rebuilds it."""


class Fans:
    """Fan and pump headers of a simulated nct6799 (docs/api.md, /api/fans)."""

    def __init__(self, sim, a):
        self.sim, self.rng = sim, random.Random(a.seed + 1)
        self.needed = bool(a.fans_access)  # the firmware reserves the chip until access is allowed and active
        self.allowed = self.active = False
        self.blind = set()  # sensor ids that cannot be read (dev switch)
        self.sensors = [["cpu", "CPU (Tctl)", 42.0], ["nct6799-temp1", "SYSTIN", 33.0], ["nct6799-temp2", "CPUTIN", 37.5],
                        ["spd5118-temp1", "DIMM A2", 38.2], ["nvme-temp1", "Composite", 41.0]]

        def header(n, name, mode, max_rpm, **kw):
            return {"id": f"nct6799-pwm{n}", "chip": "nct6799", "label": kw.get("label"), "name": name,
                    "controllable": kw.get("controllable", True), "reason": kw.get("reason"), "mode": mode,
                    "fixed_pct": kw.get("fixed_pct"), "curve": kw.get("curve"), "failsafe": False, "stalled": False,
                    "_max": max_rpm, "_duty": 40.0, "_target": None, "_rpm": 0, "_stuck": False, "_zero": None,
                    "_blind": None, "_ident": 0.0, "_spun": False}

        self.headers = [
            header(1, "CPU fan", "bios", 1850, label="CPU_FAN"),
            header(2, "Pump", "curve", 3100, curve={"sources": ["cpu", "nct6799-temp2"], "points": [[35, 55], [55, 70], [75, 100]],
                                                  "hysteresis_c": 3, "ramp_pct_per_s": 8}),
            header(3, None, "fixed", 1500, fixed_pct=55),
            header(4, None, "bios", 1200, controllable=False,
                   reason="The board's fan controller driver offers no speed control for this header."),
        ]

    def boot(self):
        self.active = self.allowed
        if self.active:
            self.needed = False
        for h in self.headers:
            h.update(stalled=False, failsafe=False, _zero=None, _blind=None, _spun=False)

    @property
    def available(self):
        return not self.needed

    def find(self, hid):
        return next((h for h in self.headers if h["id"] == hid), None)

    def temp(self, sid):
        if sid in self.blind:
            return None
        return next((round(s[2], 1) for s in self.sensors if s[0] == sid), None)

    def tick(self, tctl):
        t = time.time()
        self.sensors[0][2] = tctl
        self.sensors[2][2] += (tctl * 0.55 + 14 - self.sensors[2][2]) * 0.1
        for s in self.sensors[1:]:
            s[2] += self.rng.uniform(-0.08, 0.08)
        if not self.available:
            return
        for h in self.headers:
            target = None
            if h["mode"] == "fixed":
                target = float(h["fixed_pct"])
            elif h["mode"] == "curve":
                temps = [v for v in (self.temp(s) for s in h["curve"]["sources"]) if v is not None]
                if temps:
                    h["_blind"], pts = None, h["curve"]["points"]
                    hot = max(temps)
                    target = float(pts[0][1] if hot <= pts[0][0] else pts[-1][1])
                    for (t0, d0), (t1, d1) in zip(pts, pts[1:]):
                        if t0 <= hot <= t1:
                            target = d0 + (d1 - d0) * (hot - t0) / (t1 - t0)
                    if h["failsafe"]:
                        h["failsafe"] = False
                        self.sim.log("info", None, f"{h['name'] or h['id']}: a curve sensor is readable again; failsafe ended")
                else:
                    h["_blind"] = h["_blind"] or t
                    if t - h["_blind"] >= 10 and not h["failsafe"]:
                        h["failsafe"] = True
                        self.sim.log("warn", None, f"{h['name'] or h['id']}: no sensor of its curve readable for 10 s; running at 100 % (failsafe)")
                    target = 100.0 if h["failsafe"] else h["_target"] or 100.0
            h["_target"] = None if target is None else round(target)
            if t < h["_ident"]:
                h["_duty"] = 100.0
            elif target is None:  # BIOS in control: its own quiet curve
                h["_duty"] += (max(28.0, min(100.0, 28 + (tctl - 40) * 1.6)) - h["_duty"]) * 0.3
            else:
                step = h["curve"]["ramp_pct_per_s"] if h["mode"] == "curve" else 100
                h["_duty"] += max(-step, min(step, target - h["_duty"]))
            spin = h["_max"] * (0.12 + 0.88 * h["_duty"] / 100)
            h["_rpm"] = 0 if h["_stuck"] else int(spin + self.rng.uniform(-18, 18))
            h["_spun"] = h["_spun"] or h["_rpm"] > 0
            # stalled: commanded to 20 % or more, spun before, 0 RPM for 10 s
            if target is not None and target >= 20 and h["_spun"] and h["_rpm"] == 0:
                h["_zero"] = h["_zero"] or t
                if t - h["_zero"] >= 10 and not h["stalled"]:
                    self.stall(h)
            else:
                h["_zero"] = None

    def stall(self, h):
        h["stalled"] = True
        # the owner's name for the header (first letter capitalised), or "Fan header <id>"
        subject = h["name"][:1].upper() + h["name"][1:] if h["name"] else f"Fan header {h['id']}"
        reason = f"{subject} stopped (0 RPM for 10 s at {h['_target']} %)."
        self.sim.log("error", None, reason)
        if self.sim.s and self.sim.act and self.sim.act["kind"] in ("test", "wait"):
            self.sim.pause(reason=reason)
        self.sim.bump()

    def clear_stalled(self):
        for h in self.headers:
            h.update(stalled=False, _zero=None)

    def telemetry(self):
        if not self.available:
            return []
        return [{"id": h["id"], "name": h["name"], "rpm": h["_rpm"], "duty_pct": round(h["_duty"])}
                for h in self.headers if h["_rpm"] > 0 or h["mode"] != "bios"]

    def body(self):
        rows = []
        for h in self.headers if self.available else []:
            row = {k: copy.deepcopy(v) for k, v in h.items() if not k.startswith("_")}
            row.update(rpm=h["_rpm"], duty_pct=round(h["_duty"]), target_pct=h["_target"])
            rows.append({k: row[k] for k in ("id", "chip", "label", "name", "rpm", "duty_pct", "target_pct", "controllable",
                                             "reason", "mode", "fixed_pct", "curve", "failsafe", "stalled")})
        return {"available": self.available,
                "reason": None if self.available else "A fan controller was found (NCT6799D-R at 0x2e:0x290), but the firmware (ACPI) reserves its I/O ports: allow firmware access to the fan controller and reboot.",
                "access": {"needed": self.needed, "allowed": self.allowed, "active": self.active},
                "sensors": [{"id": s[0], "label": s[1], "temp_c": self.temp(s[0])} for s in self.sensors],
                "headers": rows}

    def put(self, body):
        if not self.available:
            raise ApiError(412, "Fan control is not available in this boot.")
        want = body.get("headers") if isinstance(body, dict) else None
        if not isinstance(want, dict):
            raise ApiError(400, "invalid fan settings", {"errors": [{"header": None, "field": None, "message": "headers must be an object keyed by header id"}]})
        errors, plans, known = [], [], {s[0] for s in self.sensors}
        for hid, cfg in want.items():
            err = lambda field, message, hid=hid: errors.append({"header": hid, "field": field, "message": message})
            h = self.find(hid)
            if not h or not isinstance(cfg, dict):
                err(None, "This board has no such fan header.")
                continue
            mode = cfg.get("mode", h["mode"])
            plan = {"mode": mode}
            if mode not in ("bios", "fixed", "curve"):
                err("mode", "The mode is BIOS, fixed or curve.")
            elif mode != "bios" and not h["controllable"]:
                err("mode", f"This header cannot be controlled: {h['reason']}")
            if "fixed_pct" in cfg or mode == "fixed":
                pct = cfg.get("fixed_pct", h["fixed_pct"])
                if not is_int(pct) or not 20 <= pct <= 100:
                    err("fixed_pct", f"Must be between 20 and 100, not {pct}." if "fixed_pct" in cfg else "A fixed duty between 20 and 100 is needed.")
                plan["fixed_pct"] = pct
            if mode == "curve":
                c = cfg.get("curve", h["curve"])
                if not isinstance(c, dict):
                    err("mode", "A curve is needed for this mode.")
                    c = None
                if c is not None:
                    # as zc-hw's validate_curve: a field path (with the 0-based entry) and a sentence without the key
                    src, pts = c.get("sources"), c.get("points")
                    hyst, ramp = c.get("hysteresis_c", 3), c.get("ramp_pct_per_s", 8)
                    num_ok = lambda v: isinstance(v, (int, float)) and not isinstance(v, bool)
                    src = src if isinstance(src, list) else []
                    pts = pts if isinstance(pts, list) and all(isinstance(p, list) and len(p) == 2 and num_ok(p[0]) and num_ok(p[1]) for p in pts) else []
                    if not 1 <= len(src) <= 4:
                        err("curve.sources", f"Choose 1 to 4 sensors, not {len(src)}.")
                    for i, sid in enumerate(src):
                        if sid not in known:
                            err(f"curve.sources.{i}", f'There is no sensor "{sid}".')
                        if sid in src[:i]:
                            err(f"curve.sources.{i}", f'The sensor "{sid}" is listed twice.')
                    if not 2 <= len(pts) <= 8:
                        err("curve.points", f"A curve has 2 to 8 points, not {len(pts)}.")
                    for i, (tc, d) in enumerate(pts):
                        if not 0 <= tc <= 120:
                            err(f"curve.points.{i}", f"The temperature ({tc:g}) must be between 0 and 120.")
                        if not 0 <= d <= 100:
                            err(f"curve.points.{i}", f"The duty ({d:g}) must be between 0 and 100.")
                        if i and tc <= pts[i - 1][0]:
                            err(f"curve.points.{i}", f"The temperature ({tc:g}) must be higher than the previous point's ({pts[i - 1][0]:g}).")
                        if i and d < pts[i - 1][1]:
                            err(f"curve.points.{i}", f"The duty ({d:g}) must not be lower than the previous point's ({pts[i - 1][1]:g}).")
                    if not num_ok(hyst) or not 0 <= hyst <= 10:
                        err("curve.hysteresis_c", f"Must be between 0 and 10, not {hyst}.")
                    if not num_ok(ramp) or not 1 <= ramp <= 100:
                        err("curve.ramp_pct_per_s", f"Must be between 1 and 100, not {ramp}.")
                    plan["curve"] = {"sources": src, "points": pts, "hysteresis_c": hyst, "ramp_pct_per_s": ramp}
            if "name" in cfg:
                name = cfg["name"]
                if name is not None and not name_ok(name, 24):
                    err("name", "Use 1 to 24 characters, none of them invisible or a control character.")
                plan["name"] = name
            for field in h.pop("_reject", []):  # POST /dev/fan?reject=…: the next PUT of this header is refused at these fields
                entry = field.rsplit(".", 1)[0] + ".<i>" if field[-1].isdigit() else field
                err(field, {"curve.points.<i>": "The temperature (40) must be higher than the previous point's (50).",
                            "curve.points": "A curve has 2 to 8 points, not 9.",
                            "curve.sources.<i>": "The sensor \"cpu\" is listed twice.",
                            "curve.sources": "Choose 1 to 4 sensors, not 5."}.get(entry, "Must be between 0 and 10, not 30."))
            plans.append((h, plan))
        if errors:
            raise ApiError(400, "invalid fan settings", {"errors": errors})
        for h, plan in plans:
            h.update(copy.deepcopy(plan))
            if h["mode"] != "curve":
                h["failsafe"], h["_blind"] = False, None
        self.clear_stalled()
        self.sim.log("info", None, "Fan settings changed by a paired device")
        self.sim.bump()
        return self.body()

    def identify(self, hid):
        h = self.find(hid) if self.available else None
        if not h or not h["controllable"]:
            raise ApiError(400, f"{hid}: unknown or not controllable")
        if time.time() < h["_ident"]:
            raise ApiError(409, f"{hid} is being identified already")
        h["_ident"] = time.time() + 8
        return {}

    def access(self, body):
        allow = body.get("allow") if isinstance(body, dict) else None
        if not isinstance(allow, bool):
            raise ApiError(400, "allow must be true or false")
        if self.sim.a.efi_readonly:
            raise ApiError(412, "The stick's EFI partition cannot be written, so the setting was not stored.")
        self.allowed = allow
        self.sim.log("warn", None, f"Kernel option acpi_enforce_resources=lax {'switched on' if allow else 'removed'} for the next boots by a paired device")
        return {"needed": self.needed, "allowed": self.allowed, "active": self.active}


class Sim:
    def __init__(self, a):
        self.a = a
        self.cond = threading.Condition()
        self.rng = random.Random(a.seed)
        self.chaos_rng = random.Random()
        self.n = a.cores
        self.events, self.next_event, self.gen = [], 1, 0
        self.config = copy.deepcopy(DEFAULT_CONFIG)
        self.sessions, self.next_session, self.next_test = [], 1, 1
        self.max_mhz = [5450 - 25 * self.rng.randint(0, 6) for _ in range(self.n)]
        # CPPC highest_perf per core: the owner's 7700X on 8 cores, else made up
        self.rating = ([196, 196, 191, 166, 176, 171, 186, 181] if self.n == 8
                       else [166 + 5 * self.rng.randint(0, 6) for _ in range(self.n)])
        self.mhz = [3000.0] * self.n
        self.tel = {"at": now_ms(), "tctl_c": 42.0, "package_w": 32.0, "vcore_v": 0.95, "core_mhz": {}}
        self.last_tel = 0.0
        self.down_until = 0.0
        self.s = None
        self.act = None
        self.ff = False
        self.preflight_fail = a.preflight_fail
        self.devices = {}  # id -> {id, name, created_at, last_seen_at, key, counter}
        # pairing_id -> {code, expires (time.time or None), console, by (device id of an add-device code)}
        self.codes = {}
        self.force_stale = []  # POST /dev/stale: answers the next signed requests get, in order
        self.power_at = None  # (action, time.time) while a power action is under way
        self.shaper_check = None  # the newest Curve Shaper check's result (`/api/system` `curve_shaper.check`)
        self.exchange_at = now_ms()  # the readable copies on the ZENCURVE drive, written at start
        self.power_boot = False
        self.epoch, self.mono0 = secrets.token_hex(4), time.monotonic() - 86400.0
        self.streams, self.max_streams = 0, 32
        self.net_down = False  # no default route yet: the tool fetcher waits
        # One core slows its own clock at deep offsets ("real"); "oneoff": only its first tuned run was slow;
        # "none": every core gains as expected. POST /dev/jump?to=complete_oneoff | complete_nostretch set it.
        self.stretch_core, self.stretch_mode = self.n - 1, "real"
        # `ui_build`: an id of every served file's path and bytes (web/ without web/dev/), as the daemon computes it
        # for its embedded copy. Here the files are read from disk, so POST /dev/ui-build stands in for a new image.
        digest = hashlib.sha256()
        for f in sorted(p for p in WEB.rglob("*") if p.is_file() and "dev" not in p.relative_to(WEB).parts and "__pycache__" not in p.parts):
            digest.update(f.relative_to(WEB).as_posix().encode() + b"\0" + f.read_bytes())
        self.ui_build = digest.hexdigest()[:16]
        self.stock_checks = {}  # machine id -> {passed_at, bench}: the stock check that passed there
        self.diag_running, self.diag_next = False, None  # GET /api/diagnostics; POST /dev/diag?next=500|503
        self.telemetry_busy = 0  # POST /dev/telemetry-busy: GET /api/telemetry answers 503 this many times
        # "Run a test": every check this machine ran, newest first; the running one; its step's clock; a crash to recover from
        self.checks, self.next_check, self.chk, self.chk_act, self.chk_down = [], 1, None, None, None
        self.inconclusive = None  # POST /dev/jump?to=recheck_error: this core's step alone ends without a result (`error`)
        self.fans = Fans(self, a)
        self.new_console_code(a.pair_code)
        self._seed_history()
        self._seed_checks()
        self.boot(fresh=True)
        self._seed_telemetry()

    def clock(self):
        return {"epoch": self.epoch, "ms": int((time.monotonic() - self.mono0) * 1000)}

    @property
    def stock_check(self):
        return self.stock_checks.get(self.machine_id)

    @stock_check.setter
    def stock_check(self, value):
        if value is None:
            self.stock_checks.pop(self.machine_id, None)
        else:
            self.stock_checks[self.machine_id] = value

    # ----------------------------------------------------------------- pairing and devices
    def new_console_code(self, code=None):
        t = time.time()
        for c in self.codes.values():  # the replaced code stays valid for 60 s: a scan in progress still works
            if c["console"]:
                c.update(console=False, expires=t + CONSOLE_GRACE_S)
        code = code or new_code()
        self.console_code, self.console_at = code, t
        self.codes[pairing_id(code)] = {"code": code, "expires": None, "console": True, "by": None}
        shown = "-".join(code[i:i + 4] for i in range(0, CODE_LEN, 4))
        host = "127.0.0.1" if self.a.host in ("0.0.0.0", "") else self.a.host
        print(f"console pairing code: {shown}   http://{host}:{self.a.port}/#pair={code}", flush=True)
        print(f"  as on the machine's own screen (QR): http://{host}:{self.a.port}/dev/tty", flush=True)

    def pair(self, body, addr):
        t = time.time()
        if not isinstance(body, dict):
            raise ApiError(400, "body must be a JSON object")
        pid, nonce, name, sent = (body.get(k) for k in ("pairing_id", "client_nonce", "name", "mac"))
        if not (isinstance(pid, str) and isinstance(sent, str) and isinstance(nonce, str) and isinstance(name, str)):
            raise ApiError(400, "pairing_id, client_nonce, name and mac are required strings")
        if not re.fullmatch(r"[0-9a-f]{32}", nonce):
            raise ApiError(400, "client_nonce must be 32 lowercase hex characters")
        if not name_ok(name):
            raise ApiError(400, "name must be 1-40 characters, trimmed, without control or format characters")
        entry = self.codes.get(pid)
        good = bool(entry) and (entry["expires"] is None or entry["expires"] > t)
        secret = entry["code"].encode() if entry else b""
        good = good and hmac.compare_digest(mac(secret, f"zc-pair-v1\n{pid}\n{nonce}\n{name}").hex(), sent)
        if not good:  # no attempt limit: the same answer for an unknown, used or expired code and a wrong mac
            raise ApiError(403, "pairing code not valid", {"code": "bad_pairing"})
        for did in [d["id"] for d in self.devices.values() if time.time() - d["used"] > KEY_IDLE_DAYS * 86400]:
            del self.devices[did]  # docs/api.md: the limit counts after expired keys were removed
        if len(self.devices) >= MAX_DEVICES:
            raise ApiError(409, f"{MAX_DEVICES} devices are paired already; revoke one first", {"code": "device_limit"})
        del self.codes[pid]
        server_nonce = secrets.token_hex(16)
        key = mac(secret, f"zc-device-key-v1\n{nonce}\n{server_nonce}")
        device_id = secrets.token_hex(8)
        self.devices[device_id] = {"id": device_id, "name": name, "created_at": now_ms(), "last_seen_at": None,
                                   "key": key, "counter": 0, "used": t}
        self.log("info", None, "A device was paired")
        if entry["console"]:
            self.new_console_code()
        return {"device_id": device_id, "server_nonce": server_nonce,
                "confirm": mac(key, f"zc-pair-confirm-v1\n{device_id}").hex()}

    def device_row(self, d, current):
        return {"id": d["id"], "name": d["name"], "created_at": d["created_at"],
                "last_seen_at": d["last_seen_at"], "current": d is current}

    def register_code(self, dev, counter, body):
        wrapped = body.get("wrapped") if isinstance(body, dict) else None
        if not isinstance(wrapped, str) or not re.fullmatch(r"[0-9a-f]{%d}" % (CODE_LEN * 2), wrapped):
            raise ApiError(400, f"wrapped must be {CODE_LEN * 2} lowercase hex characters")
        pad = mac(dev["key"], f"zc-wrap-v1\n{counter}")[:CODE_LEN]
        raw = bytes(a ^ b for a, b in zip(bytes.fromhex(wrapped), pad))
        code = raw.decode("ascii", "replace")
        if not re.fullmatch(r"[A-Z2-7]{%d}" % CODE_LEN, code):
            raise ApiError(400, "the unwrapped bytes are not a pairing code")
        t = time.time()
        for pid in [p for p, c in self.codes.items() if c["expires"] is not None and c["expires"] <= t]:
            del self.codes[pid]
        pid = pairing_id(code)
        if pid in self.codes:
            raise ApiError(400, "that code is pending already")
        if sum(c["by"] is not None for c in self.codes.values()) >= MAX_PENDING_CODES:
            raise ApiError(409, f"{MAX_PENDING_CODES} add-device codes are pending already; wait for one to expire",
                           {"code": "too_many_codes"})
        self.codes[pid] = {"code": code, "expires": t + CODE_TTL_S, "console": False, "by": dev["id"]}
        return {"pairing_id": pid, "expires_at": int((t + CODE_TTL_S) * 1000)}

    def revoke(self, target, by):
        del self.devices[target["id"]]
        for pid in [p for p, c in self.codes.items() if c["by"] == target["id"]]:
            del self.codes[pid]  # the codes it registered go with it
        self.log("warn", None, "A device unpaired itself" if target is by else "A device was revoked by a paired device")

    # ----------------------------------------------------------------- plumbing
    def bump(self):
        with self.cond:  # RLock: re-entrant from callers that already hold it
            self.gen += 1
            self.cond.notify_all()

    def log(self, level, core, message):
        # as the tuner's log: every line a sentence, capital first, full stop last
        message = message[:1].upper() + message[1:]
        if not message.endswith((".", "!", "?")):
            message += "."
        self.events.append({"id": self.next_event, "session": self.s["id"] if self.s else None,
                            "at": now_ms(), "level": level, "core": core, "message": message})
        self.next_event += 1
        self.bump()

    def events_after(self, after, limit=None):
        lo, hi = 0, len(self.events)
        while lo < hi:  # ids ascend: binary search for the first id > after
            mid = (lo + hi) // 2
            if self.events[mid]["id"] <= after:
                lo = mid + 1
            else:
                hi = mid
        return self.events[lo:lo + limit] if limit else self.events[lo:]

    def is_down(self):
        return time.time() < self.down_until

    def real(self, nominal):
        return max(2.0, nominal / self.a.speed)

    def _seed_history(self):
        """Two machine profiles (docs/api.md "Machines"): another PC with its history, and this one."""
        t = now_ms()
        model = CPU_MODELS.get(self.n, f"AMD Ryzen {self.n}-Core Processor")
        day = 86400000
        self.machines = [
            {"id": 1, "name": "Workshop PC", "label": "MSI MAG B650 TOMAHAWK WIFI · Ryzen 9 7950X",
             "board": {"vendor": "Micro-Star International Co., Ltd.", "name": "MAG B650 TOMAHAWK WIFI", "id": "strong"},
             "cpu": {"model": CPU_MODELS[16], "id_kind": "ppin"}, "first_seen_at": t - 41 * day, "last_seen_at": t - 20 * day},
            {"id": 2, "name": None, "label": f"ASUS ROG STRIX X670E-E GAMING WIFI · {model.replace('AMD ', '').split(' ' + str(self.n) + '-Core')[0]}",
             "board": {"vendor": "ASUSTeK COMPUTER INC.", "name": "ROG STRIX X670E-E GAMING WIFI", "id": "strong"},
             "cpu": {"model": model, "id_kind": "fingerprint"}, "first_seen_at": t - 9 * day, "last_seen_at": t},
        ]
        self.machine_id, self.undecided = 2, bool(self.a.undecided)
        rng = random.Random(self.a.seed + 7)
        # This machine passed its stock check with its last completed session (docs/api.md, `machine.stock_check`).
        if not self.a.no_stock_check:
            self.stock_check = {"passed_at": t - 2 * day, "bench": self.bench_summary({c: 0 for c in range(self.n)}, list(range(self.n)))}
        for machine, cpu, n, bios, status, reason, age, done, tests, hours, crashes in (
                (1, CPU_MODELS[16], 16, "1.74", "stopped", "Stopped from a paired device", 40, 5, 310, 6.5, 2),
                (1, CPU_MODELS[16], 16, "1.74", "completed", None, 21, 16, 1490, 31.0, 5),
                (2, model, self.n, "3854", "stopped", "Stopped from a paired device", 5, 3, 240, 4.2, 1),
                (2, model, self.n, "3854", "completed", None, 2, self.n, 1380, 19.5, 3)):
            sid = self.next_session
            self.next_session += 1
            rows = [{"core": c, "phase": "hardened" if c < done else "not_started", "current": 0,
                     "best": rng.randint(-44, -12) if c < done else None, "baseline": 0,
                     "provisional": status != "completed", "in_test": False, "crash_count": 0, "thermal_aborts": 0,
                     "tested_s": int(hours * 3600 / n), "hardening_tier": None, "note": None} for c in range(n)]
            # this machine's sessions were benchmarked (the stopped one only at stock); the other machine's predate it
            bench = None
            if machine == 2:
                tuned = {r["core"]: min(0, r["best"] + 2) for r in rows if r["best"] is not None}
                bench = {"stock": self.stock_check["bench"] if self.stock_check else self.bench_summary({c: 0 for c in range(n)}, list(range(n))),
                         "tuned": self.bench_summary(tuned, list(range(n))) if status == "completed" else None, "margin_steps": 2, "margin": 2}
            self.sessions.append({"id": sid, "machine": machine, "created_at": t - age * day, "updated_at": t - age * day + int(hours * 3600000),
                                  "status": status, "status_reason": reason, "cpu_model": cpu, "bios_version": bios,
                                  "cores_done": done, "cores_total": n, "rows": rows, "order": list(range(n)), "tests": [],
                                  "bench": bench, "_tests": tests, "_tested_s": int(hours * 3600), "_crashes": crashes})

    # ----------------------------------------------------------------- benchmark (Workload::Bench)
    def single_result(self, c, off, run=0):
        """One core alone at `off`: the evidence table with 8 cores, its shape otherwise. `run` > 0: a repeated measurement."""
        steps, w0 = abs(off), 69.0
        # `ref`: the offset the tuned numbers belong to; between stock and it the clock is a line
        if self.n == 8:
            ref, stock, tuned, score0, score1, w1 = EVIDENCE[c]
            ref = abs(ref)
        else:
            ref, stock = 30, self.max_mhz[c] - 60.0
            tuned, w1 = stock + 6.5 * ref, 64.0
            score0, score1 = stock * 79.5, tuned * 79.3
        stretched = c == self.stretch_core and (self.stretch_mode == "real" or (self.stretch_mode == "oneoff" and run == 0))
        if stretched:
            if self.n != 8:
                tuned, w1 = stock + 46.0, 49.0
                score1 = tuned * 79.3
            # Up to 15 counts the core gains like its neighbour at shallow offsets (8.3 MHz a count); deeper down
            # its voltage is too low, it stretches its clock, and the gain falls back to what it shows at `ref`.
            knee, top = 15, 8.3 * 15
            gain = 8.3 * steps if steps <= knee else top - (steps - knee) * (top - (tuned - stock)) / (ref - knee)
            watts = w0 - (w0 - 62.0) * steps / knee if steps <= knee else 62.0 - (62.0 - w1) * (steps - knee) / (ref - knee)
        else:
            if c == self.stretch_core:  # the same core without the stretch: the rate of the others
                tuned, w1 = stock + 6.52 * ref, 64.5
                score1 = tuned * 79.3
            gain, watts = (tuned - stock) / ref * steps, w0 + (w1 - w0) * steps / ref
        mhz = stock + gain
        k0, k1 = score0 / stock, score1 / tuned  # score per MHz at stock and at `ref`
        k = k0 + (k1 - k0) * min(1.0, steps / ref)
        rng = random.Random(f"{self.a.seed}|{c}|{off}|{run}")
        wobble = 1 + rng.uniform(-0.0004, 0.0004) if run else 1.0  # a repeated run never lands on the same number
        return {"score": round(mhz * k * wobble, 1), "effective_mhz": round(mhz * wobble, 1),
                "package_w": None if self.a.null_sensors else round(watts, 1), "max_temp_c": round(67.5 - steps * 0.06, 1)}

    def bench_result(self, cores, co, run=0):
        """A BenchResult: clocks and score rise with more negative CO on the loaded cores (docs/api.md, `session.bench`)."""
        if len(cores) == 1:
            return self.single_result(cores[0], co.get(cores[0], 0), run)
        rng = random.Random(f"{self.a.seed}|{sorted(cores)}|{sorted(co.items())}")
        gain = -sum(co.get(c, 0) for c in cores) / len(cores)  # average counts of undervolt
        # the owner's 7700X: 3346819 at 5273 MHz on all 8 cores at stock, about +4 % tuned
        mhz = 5278 - 0.6 * len(cores) + gain * 8.4 + rng.uniform(-4, 4)
        watts, temp = 96.0 + 5.6 * len(cores) - gain * 0.42, 90.5 - gain * 0.11
        return {"score": round(mhz * 79.4 * len(cores) * (1 + rng.uniform(-0.002, 0.002)), 1),
                "effective_mhz": round(mhz, 1), "package_w": None if self.a.null_sensors else round(watts + rng.uniform(-0.5, 0.5), 1),
                "max_temp_c": round(temp + rng.uniform(-0.4, 0.4), 1)}

    def bench_summary(self, co, order):
        return {"all_core": self.bench_result(order, co), "single_core": {str(c): self.bench_result([c], co) for c in order}}

    def bench_stage(self, which, co):
        """The benchmark as tests: every tuned core at once, then each alone, the others idle (docs/api.md, `session.bench`)."""
        s = self.s
        cfg, order = s["cfg"], s["order"]
        at = "at stock settings" if which == "stock" else "at tuned values"  # the tuner's labels
        summary = {"all_core": None, "single_core": {}}
        self.log("info", None, f"Benchmark {at}: all {len(order)} cores for {cfg['bench_all_core_seconds']} s, then each core alone for {cfg['bench_single_core_seconds']} s.")
        res = yield self.T(f"benchmark {at}: all cores together", {"kind": "bench"}, order, co, cfg["bench_all_core_seconds"])
        self._replan_if(res)
        summary["all_core"] = self.bench_result(order, co)
        s["bench"][which] = summary
        for c in order:
            alone = f"core {c} alone" if which == "stock" else f"core {c} alone at {co[c]}"
            res = yield self.T(f"benchmark {at}: {alone}, the others idle", {"kind": "bench"}, [c], co, cfg["bench_single_core_seconds"])
            self._replan_if(res)
            summary["single_core"][str(c)] = self.bench_result([c], co)
        self.log("info", None, f"Benchmark {at} finished: all-core score {summary['all_core']['score']:.0f}.")

    def tuned_offsets(self):
        """What the tuned benchmark runs at: each validated best, `bench_margin_steps` fine steps toward its baseline."""
        s = self.s
        back = s["cfg"]["bench_margin_steps"] * s["cfg"]["fine_step"]
        tuned = {}
        for c in s["order"]:
            row = s["rows"][c]
            best, base = row["best"], row["baseline"]
            tuned[c] = base if best is None or row["phase"] == "excluded" else (min(base, best + back) if best < base else max(base, best - back))
        return tuned

    def tuned_stage(self):
        """The tuned benchmark, then the relative clock check of every core that gained much less than the others."""
        tuned = self.tuned_offsets()
        self.s["perf"] = {}
        yield from self.bench_stage("tuned", tuned)
        yield from self.perf_check(tuned)

    def perf_check(self, tuned):
        """zc-tuner's check (target/contract-round-g.md 1.2, 1.3): `perf` per core as /api/results serves it."""
        s = self.s
        cfg, order, bench = s["cfg"], s["order"], s["bench"]
        if not bench["stock"] or not bench["tuned"]:
            return
        mhz = lambda which, c: bench[which]["single_core"][str(c)]["effective_mhz"]
        steps = {c: abs(tuned[c] - s["rows"][c]["baseline"]) for c in order if s["rows"][c]["phase"] != "excluded"}
        gain = {c: mhz("tuned", c) - mhz("stock", c) for c in steps}
        perf = s["perf"] = {}
        for c in steps:
            peers = sorted(gain[d] / steps[d] for d in steps if d != c and steps[d] >= PERF_MIN_STEPS)
            rate = None if len(peers) < 2 else (peers[len(peers) // 2] + peers[(len(peers) - 1) // 2]) / 2
            expected = None if rate is None else rate * steps[c]
            suspect = expected is not None and expected >= PERF_MIN_EXPECTED_MHZ and gain[c] < PERF_SUSPECT_RATIO * expected
            perf[c] = {"offset": tuned[c], "gain_mhz": round(gain[c], 1), "expected_mhz": None if expected is None else round(expected, 1),
                       "suspect": suspect, "clock_check": [], "checked": False, "recommended": None, "_rate": rate}
        for c in [c for c in steps if perf[c]["suspect"]]:
            p, base, fine = perf[c], s["rows"][c]["baseline"], cfg["fine_step"]
            # the tuned offset again, then 3/4, 1/2 and 1/4 of the way from the baseline, rounded toward the baseline:
            # distinct, never the baseline or the tuned offset
            offsets = [tuned[c]]
            for q in (0.75, 0.5, 0.25):
                o = base + (1 if tuned[c] > base else -1) * int(abs(tuned[c] - base) * q / fine) * fine
                if o not in offsets and o != base:
                    offsets.append(o)
            self.log("info", c, f"Core {c} gains {p['gain_mhz']:.0f} MHz at {tuned[c]}; the other cores gain about {p['_rate']:.1f} MHz per step, "
                                f"so about {p['expected_mhz']:.0f} MHz was expected. Checking whether it is slowing its own clock: "
                                f"{len(offsets)} short benchmarks.")
            for i, o in enumerate(offsets):
                res = yield self.T(f"clock check: core {c} alone at {o}, the others idle", {"kind": "bench"}, [c], {**tuned, c: o},
                                   cfg["bench_single_core_seconds"])
                self._replan_if(res)
                r = self.single_result(c, o, run=i + 1)
                p["clock_check"].append({"offset": o, "score": r["score"], "effective_mhz": r["effective_mhz"]})
            first = bench["tuned"]["single_core"][str(c)]["score"]
            at_tuned = max(first, p["clock_check"][0]["score"])
            between = p["clock_check"][1:]
            best = max((m["score"] for m in between), default=0)
            stock = mhz("stock", c)
            if best > at_tuned * (1 + PERF_FASTER_PCT / 100):
                # equal speed, more margin: the least aggressive measured offset within 0.5 % of the best score
                pick = min((m for m in between if m["score"] >= best * (1 - PERF_EQUAL_PCT / 100)), key=lambda m: abs(m["offset"] - base))
                p["recommended"] = pick["offset"]
                self.log("warn", c, f"Core {c} is fastest at {pick['offset']} (+{pick['effective_mhz'] - stock:.0f} MHz), faster than at {tuned[c]} "
                                    f"(+{p['gain_mhz']:.0f} MHz): it slows its own clock at deeper offsets. Recommended: {pick['offset']}.")
            else:
                again = p["clock_check"][0]["effective_mhz"] - stock
                self.log("info", c, f"Core {c} measured normally when its benchmark ran again (+{again:.0f} MHz at {tuned[c]}): "
                                    "the first run was a one-off. Its value stays.")
            p["checked"] = True

    def recheck_script(self):
        """POST /api/session/check-performance: the tuned benchmark and the clock check again, then complete again."""
        s = self.s
        s["phase"] = {"kind": "validating", "stage": 7, "of": 7, "index": 7}
        self.log("info", None, "Performance check asked for from a paired device: the tuned benchmark runs again.")
        yield from self.tuned_stage()

    def check_performance(self, who=WHO):
        s = self.s
        if s and s["status"] in ("running", "paused", "quarantined"):
            raise ApiError(409, "A session is active. The performance check runs on a completed session.")
        if not s or s["status"] != "completed":
            raise ApiError(409, "There is no completed session on this machine to check.")
        if s.get("unvalidated"):
            raise ApiError(409, "The session finished without validation, so there are no validated values to measure.")
        if not s["cfg"]["benchmark"] or not s["bench"]["stock"]:
            raise ApiError(409, "This session has no stock benchmark to compare with: the benchmark was switched off.")
        s["status"], s["status_reason"] = "running", None
        s["bench"]["tuned"], s["perf"] = None, {}
        s["poweroff_when_done"] = False  # a re-check never powers off unless the owner switches it on again
        s["script"] = self.recheck_script()
        self._advance(None)
        return {}

    def machine_rows(self):
        out = []
        for m in self.machines:
            mine = [s for s in self.sessions if s.get("machine") == m["id"]]
            done = [s["id"] for s in mine if s["status"] == "completed"]
            out.append({**m, "current": m["id"] == self.machine_id, "sessions": len(mine),
                        "last_completed_session": done[-1] if done else None,
                        "tests": sum(s.get("_tests", len(s["tests"])) for s in mine),
                        "tested_s": sum(s.get("_tested_s", sum(r["tested_s"] for r in s.get("rows", []))) for s in mine),
                        "crashes": sum(s.get("_crashes", sum(r["crash_count"] for r in s.get("rows", []))) for s in mine)})
        return {"machines": list(reversed(out))}

    def answer_machine(self, body):
        cpu = body.get("cpu") if isinstance(body, dict) else None
        if cpu not in ("same", "new"):
            raise ApiError(400, "cpu must be same or new")
        if not self.undecided:
            raise ApiError(409, "nothing is undecided")
        self.undecided = False
        if cpu == "same":
            self.log("info", None, "The owner confirmed the same CPU: the profile keeps its sessions; the new per-core ratings are recorded")
        else:
            old = next(m for m in self.machines if m["id"] == self.machine_id)
            new = {**copy.deepcopy(old), "id": max(m["id"] for m in self.machines) + 1, "name": None,
                   "first_seen_at": now_ms(), "last_seen_at": now_ms()}
            self.machines.append(new)
            self.machine_id = new["id"]
            if self.s and self.s["status"] != "completed":
                self.s["status"], self.s["status_reason"] = "stopped", "The CPU was replaced: this session belongs to the previous CPU."
            self.s, self.act = None, None
            self.config = copy.deepcopy(DEFAULT_CONFIG)
            self.log("warn", None, "The owner answered: a different CPU. A new machine profile was created; earlier sessions are history")
        self.bump()
        return {}

    # ----------------------------------------------------------------- "Run a test": POST/DELETE /api/check, GET /api/checks
    def _seed_checks(self):
        """One earlier run on record: Prime95 on every core alone, passed."""
        t, n = now_ms() - 26 * 3600000, self.n
        co = {str(c): EVIDENCE[c][0] for c in range(n)} if n == 8 else {str(c): -20 for c in range(n)}
        steps = [{"core": c, "state": "passed", "started_at": t + c * 300000, "ended_at": t + (c + 1) * 300000, "ran_s": 300.0,
                  "failed_cores": [], "message": None} for c in range(n)]
        self.checks.append({"id": self.next_check, "machine": self.machine_id, "cores": list(range(n)), "co": co, "mode": "each",
                            "keep_others": False, "minutes": 5,
                            "workload": {"kind": "stress", "spec": {"backend": "mprime", "mode": "avx2", "fft": "small"}, "shape": "sustained"},
                            "restore": {str(c): 0 for c in range(n)}, "state": "passed", "reason": None,
                            "started_at": t, "ended_at": t + n * 300000, "steps": steps, "curve_shaper": None})
        self.next_check += 1

    def check_current(self):
        """What every core holds right now."""
        if self.chk_act:
            return dict(self.chk_act["co"])
        return {str(c): 0 for c in range(self.n)}

    def check_rows(self, limit=20):
        return {"current": self.check_current(), "checks": copy.deepcopy(self.checks[:limit]),
                "presets": {"recheck": dict(RECHECK), "curve_shaper": dict(SHAPER)},
                "limits": {"full_pass_cap_minutes": FULL_PASS_CAP_MINUTES, "torture_minutes": dict(TORTURE_MINUTES),
                           "fft_range_k": copy.deepcopy(FFT_RANGE_K), "fft_sizes_seen": self.fft_sizes_seen(),
                           "pass_minutes": pass_minutes()}}

    def fft_sizes_seen(self):
        """The FFT sizes Prime95 reported in this machine's test runs, per `<mode>/<preset>`, ascending."""
        seen = {}
        for rec in self.checks:
            for st in rec["steps"]:
                spec = (st.get("workload") or rec.get("workload") or {}).get("spec") or {}
                cov = st.get("coverage") or {}
                if spec.get("backend") != "mprime" or not cov:
                    continue
                units = seen.setdefault(f"{spec['mode']}/{spec['fft']}", set())
                units.update(u for u in cov.get("units_done", []) + [cov.get("last_unit")] if u)
        return {k: sorted(v, key=lambda u: int(u[:-1]) * (1024 if u.endswith("M") else 1)) for k, v in seen.items()}

    def _recheck_body(self, body):
        """The recheck preset: the cores are the keys of `co`, each run alone under zencurve's own load."""
        if body.get("preset") != "recheck":
            raise ApiError(400, "The tuner has no such preset.")
        if set(body) - {"preset", "co"}:
            raise ApiError(400, "A recheck takes only the preset and, if you like, the values to recheck.")
        s = self.s
        if not s or s["status"] != "completed" or s.get("unvalidated"):
            raise ApiError(409, "There is no completed session with values to recheck: complete a session first, or choose the values yourself.")
        # the session's sheet values at the benchmark's margin (capped by test runs); `co` overrides the cores it lists
        sheet = {str(c): v for c, v in self.sheet_values(s).items()}
        co = body.get("co")
        if co is not None and not isinstance(co, dict):
            raise ApiError(400, "The offsets must be given per core.")
        co = {**sheet, **(co or {})}
        for k, v in co.items():
            if not (isinstance(k, str) and k.isdigit() and int(k) < self.n):
                raise ApiError(400, f"There is no core {k} on this CPU.")
            if not is_int(v) or not -50 <= v <= 30:
                raise ApiError(400, f"Core {k}: the offset must be a whole number from -50 to 30.")
        return sorted(int(k) for k in co), co, "each", False, dict(ZEN_LOAD), RECHECK["alone_minutes"]

    def check_start(self, body, who=WHO):
        n = self.n
        if not isinstance(body, dict):
            raise ApiError(400, "The request has no body.")
        plan = body.get("power_plan", "balanced")
        if plan not in ("high_performance", "balanced"):
            raise ApiError(400, "The power plan must be high_performance or balanced.")
        if body.get("preset") == "curve_shaper":
            return self.shaper_start(who)
        coverage = "timed"
        if body.get("preset") is not None:  # the recheck preset runs every step under high performance unless told otherwise
            plan = body.get("power_plan", "high_performance")
            cores, co, mode, keep, w, minutes = self._recheck_body({k: v for k, v in body.items() if k != "power_plan"})
        else:
            cores, co, mode, keep, w, minutes, coverage = self._check_body(body)
            if w["kind"] == "bench":  # as the stock benchmark ran
                plan = "balanced"
        return self._check_create(cores, co, mode, keep, w, minutes, body.get("preset"), who, plan, coverage)

    def shaper_start(self, who=WHO):
        """POST /api/curve-shaper/check: the Curve Shaper check as a test run on the best-rated core."""
        if self.a.curve_shaper == "unsupported":
            raise ApiError(409, "This CPU has no Curve Shaper the tuner can write: its SMU firmware does not offer it.")
        best = min(range(self.n), key=lambda c: (-self.rating[c], c))
        return self._check_create([best], {}, "each", False, dict(SHAPER_LOAD), 0, "curve_shaper", who, "balanced")

    def _check_body(self, body):
        n = self.n
        cores = body.get("cores")
        if cores is None:
            cores = list(range(n))
        if not isinstance(cores, list) or not cores or any(not is_int(c) or not 0 <= c < n for c in cores) or len(set(cores)) != len(cores):
            raise ApiError(400, "Choose at least one core of this CPU, each of them once.")
        co = body.get("co")
        co = {} if co is None else co
        if not isinstance(co, dict):
            raise ApiError(400, "The offsets must be given per core.")
        for k, v in co.items():
            if not (isinstance(k, str) and k.isdigit() and int(k) < n):
                raise ApiError(400, f"There is no core {k} on this CPU.")
            if not is_int(v) or not -50 <= v <= 30:
                raise ApiError(400, f"Core {k}: the offset must be a whole number from -50 to 30.")
        mode = body.get("mode")
        if mode not in ("each", "together"):
            raise ApiError(400, "The mode must be each or together.")
        keep = body.get("keep_others", False)
        if not isinstance(keep, bool):
            raise ApiError(400, "keep_others must be true or false.")
        w = body.get("workload")
        if isinstance(w, dict) and w.get("kind") == "memory":
            w = {"kind": "memory"}
        elif isinstance(w, dict) and w.get("kind") == "bench":
            w = {"kind": "bench"}
            if mode != "each":
                raise ApiError(400, "A benchmark runs each core alone: choose each core alone.")
        elif isinstance(w, dict) and w.get("kind") == "stress" and isinstance(w.get("spec"), dict):
            spec, shape = w["spec"], w.get("shape", "sustained")
            if spec.get("backend") not in CHECK_SHAPES or spec.get("mode") not in ENUMS["stress_mode"] or spec.get("fft") not in ENUMS["fft_preset"]:
                raise ApiError(400, "The tuner does not know this test.")
            if shape not in CHECK_SHAPES[spec["backend"]]:
                raise ApiError(400, "This test cannot run with this kind of load.")
            if shape == "spectrum" and mode != "each":
                raise ApiError(400, "Bursts with an idle watch run on one core at a time: choose each core alone.")
            # Prime95's knobs (StressSpec): minutes on each FFT size, one FFT size only; echoed in the run and its steps
            tm, pin = spec.get("torture_minutes", 1), spec.get("fft_pin_k")
            if not is_int(tm) or not TORTURE_MINUTES["min"] <= tm <= TORTURE_MINUTES["max"]:
                raise ApiError(400, f"The minutes per FFT size must be a whole number from {TORTURE_MINUTES['min']} to {TORTURE_MINUTES['max']}.")
            if spec["backend"] != "mprime" and (tm != 1 or pin is not None):
                raise ApiError(400, "Minutes per FFT size and one FFT size only apply to Prime95.")
            if pin is not None:
                lo, hi = FFT_RANGE_K[spec["fft"]]
                if not is_int(pin) or not lo <= pin <= hi:
                    raise ApiError(400, f"One FFT size of the {spec['fft']} range lies between {lo}K and {hi}K.")
            w = {"kind": "stress", "spec": {k: spec[k] for k in ("backend", "mode", "fft")}, "shape": shape}
            if spec["backend"] == "mprime":
                w["spec"].update(torture_minutes=tm, fft_pin_k=pin)
        else:
            raise ApiError(400, "The tuner does not know this test.")
        minutes = body.get("minutes")
        if w["kind"] == "bench":  # as long as the tuner's own benchmark runs a core: no minutes
            minutes = 0
        elif not is_int(minutes) or not 1 <= minutes <= 120:
            raise ApiError(400, "The minutes must be a whole number from 1 to 120.")
        # "one full pass" for Prime95 and y-cruncher: at least the minutes, at most max(minutes, 45 min)
        coverage = body.get("coverage", "timed")
        if coverage not in ("timed", "full_pass"):
            raise ApiError(400, "The length must be timed or full_pass.")
        if coverage == "full_pass" and pass_units(w.get("spec")) is None:
            raise ApiError(400, "One full pass applies to Prime95 and y-cruncher only.")
        if coverage == "full_pass" and w.get("shape") != "sustained":
            raise ApiError(400, "One full pass runs a sustained load: bursts and on/off have no pass.")
        if coverage == "full_pass" and (w.get("spec") or {}).get("fft_pin_k") is not None:
            raise ApiError(400, "One FFT size runs for its minutes: one full pass does not apply to it.")
        return cores, co, mode, keep, w, minutes, coverage

    def _check_create(self, cores, co, mode, keep, w, minutes, preset, who, plan="balanced", coverage="timed"):
        n = self.n
        s = self.s
        if self.power_at:
            raise ApiError(409, "The machine is about to reboot or power off.")
        if self.error_reason:
            raise ApiError(412, self.error_reason)
        if self.undecided:
            raise ApiError(409, "Answer first whether this is still the same CPU.")
        if s and s["status"] in ("running", "paused", "quarantined"):
            raise ApiError(409, "A tuning session is active. A test run starts with a completed session or none.")
        if self.chk:
            raise ApiError(409, "A test run is already under way. Stop it first.")
        if self.act and self.act["kind"] == "complete" and self.act.get("poweroff_at"):
            raise ApiError(409, "The machine is about to power off.")
        if not self.tools_ok():
            raise ApiError(412, "The stress tools are not downloaded and verified yet.")
        cores = sorted(cores)
        if preset == "curve_shaper":
            steps = [self._step(cores[0], role, w, None, plan, SHAPER["phase_seconds"]) for role in ("baseline", "reference", "shaper")]
        elif w["kind"] == "bench":
            steps = [self._step(c, None, w, None, plan, self.config.get("bench_single_core_seconds", 20)) for c in cores]
        elif preset == "recheck":  # both stages up front: Prime95 AVX2 large one full pass per core, then zencurve alone
            steps = [self._step(c, "full_pass", P95_LARGE, RECHECK["full_pass_minutes"], plan, goal="full_pass", keep=True) for c in cores]
            steps += [self._step(c, "alone", w, minutes, plan) for c in cores]
        else:
            steps = [self._step(c, None, w, minutes, plan, goal=coverage) for c in (cores if mode == "each" else [None])]
        rec = {"id": self.next_check, "machine": self.machine_id, "preset": preset, "cores": cores,
               "co": {str(k): v for k, v in sorted((int(k), v) for k, v in co.items())},
               "mode": mode, "keep_others": keep if mode == "each" else False, "workload": w, "minutes": minutes, "power_plan": plan,
               "coverage": coverage,
               "restore": {str(c): 0 for c in range(n)}, "state": "running", "reason": None,
               "started_at": now_ms(), "ended_at": None, "steps": steps,
               "curve_shaper": None}  # a Curve Shaper check's verdict once it reached one (as on the machine profile)
        self.next_check += 1
        self.checks.insert(0, rec)
        self.chk = rec
        name = "memory" if w["kind"] == "memory" else "benchmark" if w["kind"] == "bench" else SPEC_NAMES.get(w["spec"]["backend"], "zencurve")
        if preset == "curve_shaper":
            self.log("info", None, f"Curve Shaper check asked for from {who}: core {cores[0]} alone, Prime95 SSE at a capped clock, "
                                   f"three steps of {SHAPER['phase_seconds']} s.")
        elif w["kind"] == "bench":
            self.log("info", None, f"Check asked for from {who}: benchmark, cores {core_ranges(cores)} one at a time, "
                                   f"{steps[0]['seconds']} s each.")
        elif preset:
            self.log("info", None, f"Recheck asked for from {who}: cores {core_ranges(cores)} alone under Prime95 AVX2 large until one full pass, "
                                   f"then under zencurve's load, {RECHECK['alone_minutes']} min each, then together or a Prime95 control.")
        else:
            self.log("info", None, f"Check asked for from {who}: {name}, " + (f"cores {core_ranges(cores)} one at a time, {minutes} min each."
                                                                             if mode == "each" else f"cores {core_ranges(cores)} together for {minutes} min."))
        self._check_begin(0)
        return {"id": rec["id"]}

    @staticmethod
    def _step(core, role, w, minutes, plan, seconds=None, cores=None, goal="timed", keep=False):
        """A pending step: under which load and plan and for how long (`seconds` instead of `minutes` for a benchmark
        and the Curve Shaper check); `role` only in a preset; `cores` the pair's. The measurements are null until it passed.
        `coverage_goal` full_pass: until one full pass (`minutes` the least); `coverage` the runner's report once it ended."""
        return {"core": core, "cores": cores, "state": "pending", "started_at": None, "ended_at": None, "ran_s": None, "failed_cores": [],
                "message": None, "role": role, "workload": copy.deepcopy(w), "minutes": minutes, "seconds": seconds, "power_plan": plan,
                "coverage_goal": goal, "coverage": None, "keep_others": keep,
                "score": None, "effective_mhz": None, "package_w": None, "delta_mhz": None, "delta_pct": None, "vcore_v": None}

    def _recheck_next(self, rec):
        """The recheck's second part, once every core has run alone: together if none failed and one passed (a core
        without a result does not block it), else a Prime95 control of each core that failed."""
        alone = [st for st in rec["steps"] if st.get("role") == "alone"]
        failed = [st["core"] for st in alone if st["state"] == "failed"]
        # a core Prime95 already caught in the full pass gets no Prime95 control; any failure blocks the cores together
        caught = {st["core"] for st in rec["steps"] if st.get("role") == "full_pass" and st["state"] in ("failed", "crashed")}
        controls = [c for c in failed if c not in caught]
        if controls:
            rec["steps"] += [self._step(c, "control", P95_CONTROL, RECHECK["control_minutes"], rec["power_plan"]) for c in controls]
            self.log("info", None, f"Recheck: core{'s' if len(controls) > 1 else ''} {and_list(controls)} failed alone; "
                                   "a Prime95 control at the same value follows.")
        if failed or caught:
            return
        if any(st["state"] == "passed" for st in alone):
            # the preferred pair: the cores that share the best rating, else the best two (where Windows puts light work first)
            pair = []
            if not self.a.no_core_rating:
                by = sorted(rec["cores"], key=lambda c: (-self.rating[c], c))
                top = [c for c in by if self.rating[c] == self.rating[by[0]]]
                pair = sorted(top if len(top) > 1 else by[:2])
            if len(pair) == 2 and len(pair) < len(rec["cores"]):
                rec["steps"].append(self._step(None, "pair", ZEN_LOAD, RECHECK["pair_minutes"], "high_performance", cores=pair))
            rec["steps"].append(self._step(None, "together", ZEN_LOAD, RECHECK["together_minutes"], rec["power_plan"]))
            self.log("info", None, f"Recheck: no core failed alone; {f'cores {and_list(pair)} together, then ' if len(pair) == 2 and len(pair) < len(rec['cores']) else ''}"
                                   "all cores together follow.")

    def _recheck_reason(self, rec):
        """As zencurved writes it: one sentence per core that failed alone, with its Prime95 control."""
        steps = rec["steps"]
        full = [st for st in steps if st.get("role") == "full_pass" and st["state"] == "failed"]
        alone = [st for st in steps if st.get("role") == "alone" and st["state"] == "failed"]
        ctl = {st["core"]: st for st in steps if st.get("role") == "control"}
        together = next((st for st in steps if st.get("role") == "together"), None)
        pair = next((st for st in steps if st.get("role") == "pair"), None)

        def span(sec):
            sec = int(round(sec or 0))
            m, s = divmod(sec, 60)
            return f"{m} min {s} s" if m and s else f"{m} min" if m else f"{s} s"
        if full or alone:
            out = [f"Core {st['core']} failed under Prime95 AVX2 large after {span(st['ran_s'])}"
                   + (f", at FFT {st['coverage']['last_unit']}." if (st.get("coverage") or {}).get("last_unit") else ".") for st in full]
            for st in alone:
                c, v, k = st["core"], rec["co"][str(st["core"])], ctl.get(st["core"])
                line = f"Core {c} failed under zencurve's load after {span(st['ran_s'])}"
                if k and k["state"] == "passed":
                    line += f"; under Prime95 at the same value ({v}) it passed {span(k['ran_s'])}."
                elif k and k["state"] == "failed":
                    line += f"; under Prime95 at the same value ({v}) it failed too, after {span(k['ran_s'])}."
                else:
                    line += "."
                out.append(line)
            return " ".join(out)
        if pair and pair["state"] == "failed":
            bad = pair["failed_cores"]
            return f"Every core passed alone. The best-rated cores together ({and_list(pair['cores'])}): " + \
                (f"core{'s' if len(bad) > 1 else ''} {and_list(bad)} failed." if bad else "the load failed.")
        if together and together["state"] == "failed":
            bad = together["failed_cores"]
            return "Every core passed alone. Together, " + (f"core{'s' if len(bad) > 1 else ''} {and_list(bad)} failed." if bad else "the load failed.")
        return None

    def _check_limit(self, c, w):
        """The offset from which core `c` is unstable under workload `w` (hidden from the tuner)."""
        sustained = EVIDENCE_LIMITS[c] if self.n == 8 else (-8 if c == self.n - 2 else -30)
        if w["kind"] in ("memory", "bench"):
            return sustained
        if w["spec"]["backend"] == "zencurve":
            return BURST_LIMITS[c] if self.n == 8 else (0 if c == self.n - 2 else -22 if c == 3 else -28)
        pin = w["spec"].get("fft_pin_k")
        return self._large_limit(c, sustained) if w["spec"].get("fft") == "large" and w["spec"].get("mode") == "avx2" and pin in (None, 5600) \
            else sustained + (0 if w["shape"] == "sustained" else 1)

    def _large_limit(self, c, sustained, session=False):
        """Prime95 AVX2 large on the owner's core 7: his session 2 passed −31 under it (hardening, one full pass), his run
        11 (bursts, the other cores at their offsets, 30 min) failed it at −30, at FFT 5600K. A test run fails it from −30
        on, a session's hardening from −32 on."""
        if self.n == 8 and c == 7:
            return -32 if session else -30
        return sustained

    def _fail_unit(self, c, w):
        """The unit a failure of core `c` under `w` happens in, when the mock knows it (core 7, Prime95 AVX2 large)."""
        spec = w.get("spec") or {}
        return "5600K" if self.n == 8 and c == 7 and spec.get("backend") == "mprime" and spec.get("fft") == "large" \
            and spec.get("fft_pin_k") in (None, 5600) else None

    def _check_begin(self, i):
        rec, t = self.chk, time.time()
        step = rec["steps"][i]
        w, each = step.get("workload") or rec["workload"], step["core"] is not None
        secs = step["seconds"] if step.get("seconds") else (step.get("minutes") or rec["minutes"]) * 60
        # one full pass: as long as the pass takes, at least the minutes, at most the cap, which grows with Prime95's
        # minutes on each size: max(minutes, 45 min × those, 1.5 × the pass)
        full = step.get("coverage_goal") == "full_pass" and pass_units(w.get("spec")) is not None
        tm = (w.get("spec") or {}).get("torture_minutes") or 1
        cap = max(secs, FULL_PASS_CAP_MINUTES * 60 * tm, 1.5 * pass_seconds(w["spec"])) if full else secs
        if full:
            secs = min(max(pass_seconds(w["spec"]), secs), cap)
        loaded = [step["core"]] if each else step.get("cores") or rec["cores"]
        co = dict(rec["restore"])
        for k, v in rec["co"].items():
            if not each or rec["keep_others"] or step.get("keep_others") or int(k) == step["core"]:
                co[k] = v
        if rec.get("preset") == "curve_shaper":  # every core at 0; the reference step puts +10 on the loaded core
            co = {k: 0 for k in co}
            if step["role"] == "reference":
                co[str(step["core"])] = SHAPER["offset"]
        # what this step will show: a wrong result at the limit, a reset two counts past it
        depth = {c: self._check_limit(c, w) - co[str(c)] for c in loaded}
        crash = [c for c in loaded if depth[c] >= 2]
        failed = [c for c in loaded if 0 <= depth[c] < 2]
        outcome, frac = ("crash", 0.63) if crash else ("fail", 0.44) if failed else ("pass", 1.0)
        unit = self._fail_unit(failed[0], w) if failed else None
        units = pass_units(w.get("spec"))
        if unit and units and len(units) == 1:  # one pinned size: it fails a while into it
            frac = 0.3
        elif unit and units:  # it fails when the pass reaches that unit
            frac = min(1.0, units.index(unit) * pass_seconds(w["spec"]) / len(units) / secs + 0.01)
        # no result: zc-torture cannot prove a clean run
        if step.get("role") == "alone" and step["core"] == self.inconclusive:
            outcome, frac = "error", 1.0
        if w["kind"] == "memory":
            workload = {"kind": "memory", "mb_per_core": 1024}
        elif w["kind"] == "bench":
            workload = {"kind": "bench"}
        elif w["shape"] == "transitions":
            workload = {"kind": "transitions", "spec": w["spec"]}
        elif each:
            workload = {"kind": "single", "spectrum": w["shape"] == "spectrum", "spec": w["spec"]}
        else:
            workload = {"kind": "parallel", "spec": w["spec"]}
        phase = {"baseline": "the Curve Shaper at 0", "reference": f"Curve Optimizer {signed(SHAPER['offset'])}",
                 "shaper": f"the Curve Shaper {signed(SHAPER['offset'])} on all 15 cells"}.get(step.get("role"))
        label = (f"Curve Shaper check: core {step['core']} alone, {phase}" if rec.get("preset") == "curve_shaper"
                 else f"Check: benchmark of core {step['core']} at {signed(co[str(step['core'])])}, the others idle" if w["kind"] == "bench"
                 else f"Check: core {step['core']} alone at {co[str(step['core'])]} under Prime95 AVX2 large, one full pass, the others idle at their offsets"
                 if step.get("role") == "full_pass"
                 else f"Check: cores {core_ranges(loaded)} together, the best-rated pair" if step.get("role") == "pair"
                 else f"Check: core {step['core']} alone at {co[str(step['core'])]} under Prime95 (control), the others idle" if step.get("role") == "control"
                 else f"Check: core {step['core']} alone at {co[str(step['core'])]}, the others idle{' at their offsets' if rec['keep_others'] else ''}" if each
                 else f"Check: cores {core_ranges(loaded)} together" if len(loaded) > 1
                 else f"Check: core {loaded[0]} at {co[str(loaded[0])]}, the others idle")
        dur = self.real(secs)
        step.update(state="running", started_at=now_ms())
        # a full-pass step: `duration_s` the least it runs (its minutes), `full_pass_cap_s` the most; it ends once the pass is done
        least = (step.get("minutes") or rec["minutes"] or 0) * 60
        self.chk_act = {"i": i, "id": self.next_test, "label": label, "workload": workload, "stressed": loaded, "co": co,
                        "started": t, "started_at": now_ms(), "duration": dur, "end": t + dur * frac,
                        "outcome": outcome, "frac": frac, "failed": failed, "secs": secs, "w": w, "unit": unit,
                        "shown": self.real(least) if full else dur, "cap": self.real(cap) if full else None}
        self.next_test += 1
        self.bump()

    def _check_end(self, state, reason):
        rec = self.chk
        for st in rec["steps"]:
            if st["state"] == "pending":
                st["state"] = "not_run"
        rec.update(state=state, reason=reason, ended_at=now_ms())
        self.chk, self.chk_act = None, None
        self.exchange_at = now_ms()  # runs/latest.txt on the ZENCURVE drive
        self.log("info" if state == "passed" else "warn" if state == "stopped" else "error", None,
                 "Check passed. Every core is back at the value it had before." if state == "passed"
                 else f"Check ended: {reason} Every core is back at the value it had before.")
        self.bump()

    def _check_tick(self, t):
        a, rec = self.chk_act, self.chk
        if self.chk_down:  # the machine is back after a reset during a step: the check is recorded as crashed
            rec, step = self.chk_down
            self.chk_down = None
            self.boot()
            self.verify_tools()
            ran = sum(s["ran_s"] or 0 for s in rec["steps"])
            mins = int(ran // 60)
            into = "less than a minute" if mins == 0 else f"{mins} minute{'' if mins == 1 else 's'}"
            under = f"core {step['core']} under test" if step["core"] is not None else f"cores {core_ranges(rec['cores'])} under test"
            self.chk = rec
            self.log("warn", None, "Recovering from a crash: a check never finished and the machine rebooted")
            mce = f" The crashed boot logged a machine check on core {step['core']}." if step["core"] is not None else ""
            self._check_end("crashed", f"The machine crashed {into} into the check, {under}.{mce}")
            return
        if not a or t < a["end"]:
            return
        step = rec["steps"][a["i"]]
        nominal = a["secs"] * a["frac"]
        step.update(ran_s=round(nominal, 1))
        step["coverage"] = coverage_report(a["w"].get("spec"), nominal, a["unit"], failed=a["outcome"] in ("fail", "crash"))
        if a["outcome"] == "crash":
            step.update(state="crashed", failed_cores=[step["core"]] if step["core"] is not None else [])
            self.chk, self.chk_act, self.chk_down = None, None, (rec, step)
            self.down_until = t + self.a.downtime
            self.bump()  # wakes SSE handlers so they drop their connections
            return
        if a["outcome"] == "error":
            msg = "zc-torture ended (code 10) without proof of a clean run (none of its 2614 wake bursts ran at the core's top clock)"
            step.update(state="error", ended_at=now_ms(), message=msg)
            self.log("warn", step["core"], f"{a['label']}: no result. {msg}")
        elif a["outcome"] == "fail":
            backend = "memory" if a["w"]["kind"] == "memory" else a["w"]["spec"]["backend"]
            step.update(state="failed", ended_at=now_ms(), failed_cores=list(a["failed"]),
                        message=CHECK_FAIL[backend].format(c=a["failed"][0], u=(step["coverage"] or {}).get("last_unit") or "448K"))
            self.log("error", a["failed"][0], f"{a['label']}: failed. {step['message']}")
        else:
            step.update(state="passed", ended_at=now_ms())
            self._measure(rec, step, a)
        if rec.get("preset") == "recheck" and a["i"] + 1 == len(rec["steps"]) and all(st.get("role") in ("full_pass", "alone") for st in rec["steps"]):
            self._recheck_next(rec)
        if a["i"] + 1 < len(rec["steps"]) and rec["steps"][a["i"] + 1].get("role") == "shaper" and self.a.curve_shaper == "refused":
            self._shaper_refused()  # the SMU answers the +10 write 0xFD: the step does not run
            return
        if a["i"] + 1 < len(rec["steps"]):
            self._check_begin(a["i"] + 1)
            return
        bad = sorted({c for s in rec["steps"] for c in s["failed_cores"]})
        # as zencurved's outcome_words: each step without a result adds its sentence; such a run ends `error`
        untested = " ".join(f"Core {s['core']} could not be tested: {s['message']}." if s["core"] is not None else f"The test could not run: {s['message']}."
                            for s in rec["steps"] if s["state"] == "error")
        if rec.get("preset") == "curve_shaper":
            self._check_end("passed", self._shaper_verdict(rec))
        elif rec.get("preset"):
            reason = self._recheck_reason(rec)
            self._check_end("failed" if reason else "error" if untested else "passed", " ".join(filter(None, [reason, untested])) or None)
        elif any(s["state"] == "failed" for s in rec["steps"]):
            self._check_end("failed", f"Core{'s' if len(bad) > 1 else ''} {and_list(bad)} failed.")
        else:
            self._check_end("passed", None)

    def _measure(self, rec, step, a):
        """What a passed benchmark or Curve Shaper step adds (docs/api.md, the run's `steps`)."""
        if a["w"]["kind"] == "bench":
            c = step["core"]
            r = self.single_result(c, a["co"][str(c)])
            step.update(score=r["score"], effective_mhz=r["effective_mhz"], package_w=r["package_w"])
            stock = ((self.stock_check or {}).get("bench") or {}).get("single_core", {}).get(str(c))
            if stock and stock.get("effective_mhz"):
                d = r["effective_mhz"] - stock["effective_mhz"]
                step.update(delta_mhz=round(d, 1), delta_pct=round(d / stock["effective_mhz"] * 100, 2))
        elif rec.get("preset") == "curve_shaper":
            v = SHAPER_VCORE[self.a.curve_shaper if self.a.curve_shaper in SHAPER_VCORE else "works"]
            step["vcore_v"] = v[("baseline", "reference", "shaper").index(step["role"])]

    def _shaper_refused(self):
        """As zencurved: the firmware refuses the Curve Shaper write (status 0xFD). The +10 step does not run, the run
        passes with the refusal as its reason, and the machine's verdict is `refused` without volts."""
        self.shaper_check = {"verdict": "refused", "baseline_v": None, "reference_v": None, "shaper_v": None, "source": None, "at": now_ms()}
        self.chk["curve_shaper"] = copy.deepcopy(self.shaper_check)
        self.log("info", None, SHAPER_REFUSED)
        self._check_end("passed", SHAPER_REFUSED)

    def _shaper_verdict(self, rec):
        """The check's verdict, kept on the machine profile (`/api/system` `curve_shaper.check`); the run's `reason`."""
        base, ref, shp = (next(s["vcore_v"] for s in rec["steps"] if s["role"] == r) for r in ("baseline", "reference", "shaper"))
        co_mv, sh_mv = round((ref - base) * 1000), round((shp - base) * 1000)
        verdict = "unmeasurable" if co_mv < 10 else "works" if sh_mv * 2 >= co_mv else "no_effect" if sh_mv <= 0.15 * co_mv else "unclear"
        self.shaper_check = {"verdict": verdict, "baseline_v": base, "reference_v": ref, "shaper_v": shp, "source": "cpu_driver", "at": now_ms()}
        rec["curve_shaper"] = copy.deepcopy(self.shaper_check)
        o = signed(SHAPER["offset"])
        return {"works": f"The Curve Shaper works on this CPU: {o} on all 15 cells raised Vcore by {sh_mv} mV, Curve Optimizer {o} by {co_mv} mV.",
                "no_effect": f"This CPU ignores the Curve Shaper: {o} on all 15 cells moved Vcore by {sh_mv} mV, Curve Optimizer {o} by {co_mv} mV.",
                "unclear": f"Unclear: {o} on all 15 cells moved Vcore by {sh_mv} mV, Curve Optimizer {o} by {co_mv} mV.",
                "unmeasurable": f"Not measurable: Curve Optimizer {o} moved Vcore by only {co_mv} mV."}[verdict]

    def check_stop(self, who=WHO, reason="Stopped by the owner."):
        if not self.chk:
            raise ApiError(409, "No test of your own is running.")
        a, rec = self.chk_act, self.chk
        step = rec["steps"][a["i"]]
        step.update(state="stopped", ended_at=now_ms(), ran_s=round((time.time() - a["started"]) * self.a.speed, 1))
        step["coverage"] = coverage_report(a["w"].get("spec"), step["ran_s"])
        self._check_end("stopped", reason)
        return {}

    def boot(self, fresh=False):
        t = time.time()
        if not fresh:  # a daemon start: new clock epoch, new console code, kernel options take effect
            self.epoch, self.mono0 = secrets.token_hex(4), time.monotonic() - self.rng.uniform(20, 40)
            self.new_console_code()
            self.fans.boot()
        self.boot_id = str(uuid.UUID(int=self.rng.getrandbits(128)))
        self.boot_until = t + 2.0
        self.error_reason = None
        self.state_now, self.since_at = None, now_ms()
        self.tools = [
            {"name": "mprime", "version": "30.19b20", "state": "missing", "progress": None, "error": None, "_rate": 0.12, "_fail": False},
            {"name": "y-cruncher", "version": "0.8.7.9547", "state": "missing", "progress": None, "error": None, "_rate": 0.09, "_fail": True},
            {"name": "stressapptest", "version": "system", "state": "verified", "progress": None, "error": None, "_rate": 0, "_fail": False},
        ]
        self.retry_at = 0.0
        self.log("info", None, f"zencurved 0.1.0 started (boot {self.boot_id[:8]})")
        self.log("info", None, f"{CPU_MODELS.get(self.n, 'AMD CPU')}: {self.n} cores, SMU 84.79.204, CO range -50..30")
        if fresh:
            self.log("info", None, "Fetching stress tools: mprime 30.19b20, y-cruncher 0.8.7.9547")

    def tools_ok(self):
        return all(t["state"] == "verified" for t in self.tools)

    def verify_tools(self):
        for t in self.tools:
            t.update(state="verified", progress=None, error=None)

    # ----------------------------------------------------------------- state
    def state(self):
        if self.error_reason:
            return "error"
        if time.time() < self.boot_until or (self.act and self.act["kind"] in ("down", "recover")):
            return "starting"
        if self.chk:  # a check runs: it outranks idle and complete
            return "checking"
        if not self.s or self.s["status"] == "stopped":  # a stopped session stays for display
            return "idle" if self.tools_ok() else "fetching_tools"
        kind = self.act["kind"] if self.act else "complete"
        return {"test": "running", "wait": "waiting", "pause": "paused",
                "quarantine": "quarantined", "complete": "complete"}.get(kind, "running")

    def garble(self, obj):
        return chaos(obj, self.chaos_rng, self.a.chaos) if self.a.chaos else obj

    def status(self):
        t = time.time()
        st = self.state()
        s = self.s
        reason = self.error_reason if st == "error" else (s["reason"] if s and st in ("paused", "quarantined") else None)
        test = wait = None
        a = self.act
        if s and a and a["kind"] == "test":
            r = a["req"]
            test = {"id": a["id"], "label": r["label"], "workload": r["workload"], "stressed": r["stressed"],
                    "co": r["co"], "freq_cap_mhz": r["freq_cap_mhz"], "started_at": a["started_at"],
                    "duration_s": round(self.real(r["least"]) if r.get("least") else a["duration"], 1),
                    "elapsed_s": round(min(t - a["started"], a["duration"]), 1),
                    "full_pass_cap_s": round(self.real(r["cap_s"]), 1) if r.get("cap_s") else None}
        if self.chk_act:  # a step of a check, shown as any test (coverage only once it ended: the runner reports it then)
            c = self.chk_act
            el = min(t - c["started"], c["duration"])
            test = {"id": c["id"], "label": c["label"], "workload": c["workload"], "stressed": c["stressed"], "co": c["co"],
                    "freq_cap_mhz": None, "started_at": c["started_at"], "duration_s": round(c["shown"], 1),
                    "elapsed_s": round(el, 1), "full_pass_cap_s": None if c["cap"] is None else round(c["cap"], 1)}
        if s and a and a["kind"] == "wait":
            wait = {"reason": a["reason"], "until_at": int(a["end"] * 1000)}
        cores = self.core_rows(s) if s else []
        if s and a and a["kind"] == "complete" and a.get("poweroff_at"):
            wait = {"reason": "Powering off.", "until_at": int(a["poweroff_at"] * 1000)}
        sup = {"present": False, "armed": False, "lost": False, "last": None}
        if self.a.supervisor:
            sup = {"present": True, "armed": bool(s and st in ("running", "waiting")), "lost": False,
                   "last": {"at": now_ms() - 3 * 3600000, "cause": "heartbeat lost for 60 s", "outcome": "cold power cycle, host said HELLO after 41 s"}}
        if self.a.supervisor_lost:
            sup = {"present": False, "armed": True, "lost": True, "last": None}
        return {
            "at": now_ms(),
            **({"ui_build": self.ui_build} if self.ui_build else {}),  # ?clear=1: a daemon from before the field
            "clock": self.clock(),
            "daemon": {"state": st, "reason": reason, "since_at": self.since_at, "version": "0.1.0", "simulate": self.a.simulate_flag},
            "session": None if not s else {"id": s["id"], "created_at": s["created_at"], "status": s["status"],
                                           # round L: sheet values a later test run failed (default margin), and how long
                                           # "validate again" would take
                                           "contradicted_cores": [r["core"] for r in cores if r["contradicted"]],
                                           "validate_again_s": self.validate_again_estimate(s),
                                           # the session a validate-again session took its values from, else null
                                           "validated_from": s.get("validated_from"),
                                           "status_reason": s["status_reason"], "phase": s["phase"],
                                           "reason": s["reason"], "validation_dirty": s["validation_dirty"],
                                           "poweroff_when_done": s["poweroff_when_done"],
                                           # stock and tuned benchmark; null for a session whose state cannot be loaded
                                           "bench": copy.deepcopy(s.get("bench")),
                                           # the session's own search limit and direction (its config, not the saved one)
                                           "max_offset": s["cfg"]["max_offset"] if "cfg" in s else None,
                                           "direction": ("negative" if s["cfg"]["direction"] < 0 else "positive") if "cfg" in s else None},
            "test": test,
            "wait": wait,
            # this machine's newest check, running or ended (target/round-h-api-draft.md)
            "check": copy.deepcopy(self.checks[0]) if self.checks else None,
            "cores": cores,
            "telemetry": self.tel,
            "tools": [{k: v for k, v in tl.items() if not k.startswith("_")} for tl in self.tools],
            "supervisor": sup,
            "watchdog": {"device": "sp5100-tco", "timeout_s": 20},
            "machine": self.machine_part(),
        }

    # ----------------------------------------------------------------- test-run failures: capped and contradicted values
    def test_run_failures(self, machine):
        """check.rs `failures`: every core a step of `machine`'s test runs failed or crashed with, at the offset it held
        then. A failure that named no core (several loaded together, a crash nobody was charged with) stands for every core
        loaded then, with their offsets (`loaded`). `caps`: a stability failure of a stress load charged to that core alone
        (it alone loaded, or a machine check naming it alone), not the Curve Shaper check (`caps_core`)."""
        out = []
        for rec in self.checks:
            if rec.get("machine") != machine:
                continue
            shaper = rec.get("preset") == "curve_shaper"
            for st in rec["steps"]:
                if st["state"] not in ("failed", "crashed"):
                    continue
                offset = lambda c, rec=rec: rec["co"].get(str(c), rec["restore"].get(str(c)))
                loaded = [st["core"]] if st["core"] is not None else sorted(st.get("cores") or rec["cores"])
                named, crashed = list(st["failed_cores"]), st["state"] == "crashed"
                if named:
                    message = "The machine crashed during it." if crashed else st.get("message") or "It failed."
                else:
                    who = f"{cores_words(loaded)} ran at {'its' if len(loaded) == 1 else 'their'} values; no single core was named."
                    m = st.get("message")
                    message = (f"The machine crashed while {who}" if crashed
                               else f"{m if m.endswith(('.', '!', '?')) else m + '.'} It came while {who}" if m else "It failed.")
                started, ran = st.get("started_at"), st.get("ran_s")
                at = st.get("ended_at") or (started + int(ran * 1000) if started is not None and ran is not None else rec["started_at"])
                w = st.get("workload") or rec["workload"]
                for c in named or loaded:
                    mce = st.get("message") == f"The kernel reported a machine check on {cores_words([c])}."
                    out.append((c, {
                        "run_id": rec["id"], "at": at, "offset": offset(c) if offset(c) is not None else 0,
                        "workload_label": workload_label(w), "message": message,
                        # the FFT size or test the tool was at; a crash reports none
                        "unit": None if crashed else (st.get("coverage") or {}).get("last_unit"),
                        "loaded": [] if named else [(k, offset(k) if offset(k) is not None else 0) for k in loaded],
                        "caps": offset(c) is not None and not shaper and st.get("role") not in ("baseline", "reference", "shaper")
                        and w.get("kind") == "stress" and named == [c] and (loaded == [c] or mce)}))
        return out

    def sheet_rows(self, s, margin=None):
        """api.rs `result_cores`: each core of session `s` at `margin` (default: its benchmark's) held against this
        machine's test runs. `best`/`validated` capped by a failure charged to that core alone, any time (one count short
        of it; `note` says so), `recommended_bios` from there, `contradicted` by a failure after the session started at
        that sheet value or nearer stock that caps nothing (several cores loaded, no single core named)."""
        if margin is None:
            margin = min(10, (s.get("bench") or {}).get("margin", 2))  # a stored session without one ran at the old 2
        toward = 1 if (s.get("cfg") or {}).get("direction", -1) > 0 else -1  # a seeded history session keeps no config
        failures = self.test_run_failures(s.get("machine"))
        rows = {}
        for r in s["rows"]:
            if r["core"] not in s["order"]:
                continue
            capped = cap(failures, r["core"], r["best"], toward) if r["best"] is not None else None
            best = capped[0] if capped else r["best"]
            v = best if r["phase"] == "hardened" else None
            if v is None:
                rec = None
            elif capped and (v - r["baseline"]) * toward < 0:  # capped past the baseline: the margin goes on from there
                rec = v - toward * margin
            else:
                rec = recommended_bios(v, margin, r["baseline"])
                perf = (s.get("perf") or {}).get(r["core"])
                if perf and perf["recommended"] is not None:
                    # the clock check's offset is the sheet value; a larger margin than the benchmark's still moves it toward 0
                    rec = max(rec, perf["recommended"]) if perf["recommended"] <= 0 else min(rec, perf["recommended"])
            note = " ".join(x for x in (r.get("note"), capped and capped[1]) if x) or None
            rows[r["core"]] = {"best": best, "validated": v, "recommended_bios": rec, "note": note, "contradicted": None}
        values = {c: x["recommended_bios"] for c, x in rows.items() if x["recommended_bios"] is not None}
        at_or_less = lambda c, off: c not in values or (off - values[c]) * toward <= 0
        for c, f in failures:  # check.rs `contradictions`: of each core the latest
            if (c not in values or f["at"] <= s["created_at"] or not at_or_less(c, f["offset"])
                    or not all(at_or_less(k, o) for k, o in f["loaded"])):
                continue
            kept = rows[c]["contradicted"]
            if kept is None or kept["at"] < f["at"]:
                rows[c]["contradicted"] = {k: f[k] for k in ("run_id", "at", "offset", "workload_label", "message", "unit")}
        return rows

    def sheet_values(self, s, margin=None):
        """The sheet's value of each core that has one."""
        return {c: x["recommended_bios"] for c, x in self.sheet_rows(s, margin).items() if x["recommended_bios"] is not None}

    def core_rows(self, s):
        """`cores` of /api/status and /api/sessions/{id}: each row with its sheet's `best` (capped), `note` and
        `contradicted` at the session's own margin (api.rs `CoreJson::with_sheet`)."""
        sheet = self.sheet_rows(s) if "order" in s else {}
        return [dict(r, **({k: sheet[r["core"]][k] for k in ("best", "note", "contradicted")} if r["core"] in sheet else {"contradicted": None}))
                for r in s.get("rows", [])]

    def validate_again_estimate(self, s):
        """`session.validate_again_s`: every hardening tier of the current list on every core (one full pass where it has
        one), then the validation stages; null where validate-again is refused for the session or machine as it is (an
        open session, no values, the CPU undecided, the daemon cannot operate). Through passing states (a test run, a power
        action or its countdown, the tools downloading) it keeps its number while the request answers 409/412."""
        if not s or "cfg" not in s or s["status"] not in ("completed", "stopped") or self.undecided or self.error_reason:
            return None
        n = sum(1 for r in s["rows"] if r["best"] is not None and r["phase"] != "excluded")
        if not n:
            return None
        cfg, base = self.config, s["cfg"]["confirm_duration_seconds"]
        per_core = 0
        for t in cfg["hardening_tiers"]:
            spec = tier_spec(t)
            full = t["profile"] == "sustained" and pass_units(spec) is not None
            per_core += min(max(pass_seconds(spec), base), 45 * 60 * (spec.get("torture_minutes") or 1)) if full else base
        vd = cfg["validate_duration_seconds"]
        return n * per_core + 2 * n * vd + 4 * vd + cfg["soak_duration_seconds"]

    def validate_again(self, who=WHO):
        """POST /api/session/validate-again: a new session with the old one's values, tested again from the hardening
        tiers of the current list (one full pass each), then every validation stage; the old session stays as it was."""
        old = self.s
        if self.power_at or (self.act and self.act["kind"] == "complete" and self.act.get("poweroff_at")):
            raise ApiError(409, "The machine is about to reboot or power off.")
        if old and old["status"] in ("running", "paused", "quarantined"):
            raise ApiError(409, "A session is active: it has to complete or be stopped first.")
        if self.chk:
            raise ApiError(409, "A test run is under way. Stop it first.")
        if not old or "cfg" not in old or not any(r["best"] is not None and r["phase"] != "excluded" for r in old["rows"]):
            raise ApiError(412, "There is no session with results to validate again.")
        if self.undecided:
            raise ApiError(409, "Answer first whether this is still the same CPU.")
        sid = self.next_session
        self.next_session += 1
        rec = {k: copy.deepcopy(v) for k, v in old.items() if k != "script"}
        # its cores harden again first: validation stage 0, before stage 1
        stages = 3 + sum(bool(old["cfg"][k]) for k in ("validate_transitions", "validate_spectrum", "validate_memory", "validate_soak"))
        rec.update(id=sid, created_at=now_ms(), updated_at=now_ms(), status="running", status_reason=None, reason=None,
                   phase={"kind": "validating", "stage": 0, "of": stages, "index": 0}, validation_dirty=False, tests=[], perf={},
                   val_attempts=1, memory_fail_done=True, validated_once=True, completed_at=None, unvalidated=None, retest={},
                   replan=False, poweroff_when_done=False, full_pass=True, validated_from=old["id"])
        rec["cfg"] = {**rec["cfg"], "hardening_tiers": copy.deepcopy(self.config["hardening_tiers"])}  # the current tier list
        rec["bench"]["tuned"] = None
        for r in rec["rows"]:
            live = r["best"] is not None and r["phase"] != "excluded"
            r.update(provisional=r["phase"] != "excluded", in_test=False, hardening_tier=None,
                     phase="hardened" if live else r["phase"], current=r["best"] if live else r["baseline"])
        self.sessions.append(rec)
        self.s = rec
        self.log("info", None, f"Validate again asked for from {who}: the values of session {old['id']} are tested again as session {sid}, "
                               "every hardening test for one full pass, then every validation stage.")
        rec["script"] = self.validate_again_script()
        self._advance(None)
        return {"session_id": sid}

    def validate_again_script(self):
        s = self.s
        cfg, rows, d = s["cfg"], s["rows"], s["cfg"]["direction"]
        for c in s["order"]:
            row = rows[c]
            if row["phase"] == "excluded" or row["best"] is None:
                continue
            off, i, tiers = row["best"], 0, cfg["hardening_tiers"]
            while i < len(tiers):
                t = tiers[i]
                row["hardening_tier"] = i
                spec = tier_spec(t)
                curve = t.get("profile") == "curve"
                cap = (self.max_mhz[c] - 1250) // 50 * 50 if curve else None
                res = yield from self.run_core(c, off, "hardening_t1" if i % 2 == 0 else "hardening_t2", cfg["confirm_duration_seconds"], spec,
                                               spectrum=t.get("profile") == "spectrum", cap=cap, stage="curve" if curve else "hardening")
                if res == "pass":
                    i += 1
                    continue
                off -= d * cfg["fine_step"]
                row["best"] = off
                self.log("info", c, f"Backed off core {c}: offset {off} (was {off + d * cfg['fine_step']}).")
            row.update(phase="hardened", hardening_tier=None, current=off)
        yield from self.validation()
        if cfg["benchmark"]:
            yield from self.tuned_stage()

    def machine_part(self):
        return {"id": self.machine_id, "undecided": self.undecided, "stock_check": copy.deepcopy(self.stock_check)}

    def system(self):
        per_ccd = 6 if self.n in (6, 12) else 8
        null = self.a.no_core_rating
        rating = lambda c: None if null else self.rating[c]
        # 1 = best; equal ratings share a rank, dense (196,196,191 -> 1,1,2): the owner's cores 0 and 1 tie at #1
        rank = lambda c: None if null else 1 + len({r for r in self.rating if r > self.rating[c]})
        return {
            "cpu": {"model": CPU_MODELS.get(self.n), "generation": "zen4",
                    "cores": [{"core": c, "cpus": [c, c + self.n], "ccd": c // per_ccd, "ccx": c // per_ccd,
                               "max_mhz": self.max_mhz[c], "rating": rating(c), "rank": rank(c)} for c in range(self.n)],
                    "x3d_ccds": []},
            "smu": {"version": "84.79.204", "co_range": [-50, 30]},
            "bios": {"vendor": "American Megatrends Inc.", "version": "3854", "date": "04/03/2026",
                     "board": "ROG STRIX X670E-E GAMING WIFI"},
            "kernel": "6.17.0-zencurve",
            "boot_id": self.boot_id,
            "firmware_setup": not self.a.no_firmware_setup,
            "curve_shaper": ({"supported": False, "check": None,
                              "reason": "This CPU has no Curve Shaper the tuner can write: its SMU firmware does not offer it."}
                             if self.a.curve_shaper == "unsupported" else {"supported": True, "reason": None, "check": copy.deepcopy(self.shaper_check)}),
            "exchange": {"present": self.a.exchange != "missing", "written_at": self.exchange_at if self.a.exchange == "present" else None,
                         "error": "The ZENCURVE drive could not be mounted: its file system needs a repair that failed (fsck.fat exit 4)."
                         if self.a.exchange == "error" else None},
            "network": {"hostname": "zencurve", "addresses": ["192.168.1.50", "fe80::1c2b:3ff:fe4d:5e6f"]},
            "machine": self.machine_part(),
        }

    def diagnostics(self):
        """GET /api/diagnostics: the probe report, tool status and journal tails as one text (docs/api.md)."""
        up = time.monotonic() - self.mono0
        lines = [
            "zencurve diagnostics", f"zencurved 0.1.0 (mock)   boot {self.boot_id}", "",
            "== probe ==",
            f"cpu           {CPU_MODELS.get(self.n)} (zen4), {self.n} cores, family 25 model 97 stepping 2",
            "cpu serial    PPIN not exposed; fingerprint 9c41e07a (per-core ratings)",
            "smu           84.79.204 via ryzen_smu 0.1.5, CO range -50..30, per-core CO readable and writable",
            "board         ASUSTeK COMPUTER INC. ROG STRIX X670E-E GAMING WIFI, UUID 4c4c4544-0042-3510-8052-b7c04f4d5332",
            "bios          American Megatrends Inc. 3854 (04/03/2026), Secure Boot off",
            "memory        2 x 16 GB DDR5, configured 6000 MT/s (EXPO), rated 6000 MT/s",
            "kernel        6.17.0-zencurve  cmdline: quiet mitigations=off acpi_enforce_resources=lax",
            "sensors       k10temp (Tctl), nct6799 (6 temperatures, 7 fans, 4 controllable headers), nvme (Composite)",
            "power         powercap intel-rapl:0 (package) readable",
            "watchdog      sp5100-tco, 20 s timeout, armed",
            f"supervisor    {'ESP32 on /dev/ttyACM0, firmware 0.3' if self.a.supervisor else 'none'}",
            "network       enp6s0 192.168.1.50/24, default route via 192.168.1.1, DNS ok", "",
            "== per-core ==",
            "core  cpus    ccd  max MHz  rating  CO now",
        ]
        rows = self.s["rows"] if self.s else []
        for c in range(self.n):
            now = next((r["current"] for r in rows if r["core"] == c), 0)
            lines.append(f"{c:>4}  {c:>2},{c + self.n:<3}  {c // 8:>3}  {self.max_mhz[c]:>7}  {236 - 4 * ((c * 5) % 7):>6}  {now:>6}")
        lines += ["", "== tools =="]
        lines += [f"{tl['name']:<14}{tl['version']:<14}{tl['state']}" + (f"  {tl['error']}" if tl["error"] else "") for tl in self.tools]
        lines += ["", "== journal, this boot (last 400 lines, short-monotonic) =="]
        ev = self.events[-400:]
        for e in ev:
            mono = max(0.0, up - (ev[-1]["at"] - e["at"]) / 1000)
            core = f" core={e['core']}" if e["core"] is not None else ""
            lines.append(f"[{mono:12.6f}] zencurve zencurved[412]: {e['level'].upper():<5} zencurved::orchestrator:{core} {e['message']}")
        lines += ["", "== journal, previous boot (last 400 lines, short-monotonic) =="]
        lines += [f"[{4000 + i * 7.31:12.6f}] zencurve zencurved[398]: INFO  zencurved::orchestrator: Testing core {i % self.n}: fine search at -{20 + i % 9}."
                  for i in range(60)]
        lines += [f"[{4441.902114:12.6f}] zencurve kernel: mce: [Hardware Error]: Machine check events logged",
                  f"[{4441.902871:12.6f}] zencurve kernel: mce: [Hardware Error]: CPU 3: Machine Check: 0 Bank 5: bea0000000000108",
                  f"[{4442.117203:12.6f}] zencurve systemd[1]: zencurved.service: watchdog timeout, the supervisor power-cycles the machine", "",
                  "== kernel warnings and errors, this boot ==",
                  "[    0.412208] zencurve kernel: ACPI Warning: SystemIO range 0x0000000000000B00-0x0000000000000B08 conflicts with OpRegion 0x0000000000000B00-0x0000000000000B0F (\\GSA1.SMBI) (20250404/utaddress-204)",
                  "[    4.880114] zencurve kernel: nct6775: Enabling hardware monitor logical device mappings.",
                  "[   11.204418] zencurve kernel: ryzen_smu: loading out-of-tree module taints kernel.", ""]
        return "\n".join(lines)

    # ----------------------------------------------------------------- time
    def tick(self):
        t = time.time()
        if t < self.down_until:
            return
        a = self.act
        if t - self.console_at >= CONSOLE_ROTATE_S:
            self.new_console_code()
        if self.power_at and self.power_at[1] <= t:
            action, self.power_at = self.power_at[0], None
            if self.a.simulate_flag:
                self.log("info", None, "Simulated restart into BIOS." if action == "firmware" else f"simulated {action}")
            else:  # the machine goes away; the mock "boots" again after a while
                self.log("info", None, {"reboot": "Rebooting now", "poweroff": "Powering off now", "firmware": "Restarting into BIOS now"}[action])
                self.down_until = t + self.a.downtime * (2.5 if action == "poweroff" else 1)
                self.power_boot = True
                self.bump()
                return
        if self.power_boot:
            self.power_boot = False
            self.boot()
            self.verify_tools()
        self._check_tick(t)
        if a and a["kind"] == "complete" and a.get("poweroff_at") and a["poweroff_at"] <= t:
            a["poweroff_at"] = None
            self.log("info", None, "simulated poweroff" if self.a.simulate_flag else "Powering off.")
            self.power_at = ("poweroff", t + 0.5)
            self.bump()
        if a and a["kind"] == "down":
            self.boot()
            self.verify_tools()
            self.act = {"kind": "recover", "end": t + 2.0}
            r = a["req"]
            core = r["stressed"][0] if len(r["stressed"]) == 1 else None
            self.log("warn", None, f"Recovering from a crash: test {a['id']} ({r['label']}) never finished and the machine rebooted")
            off = r["co"].get(core, 0) if core is not None else 0
            self.log("error", core, f"The system rebooted. Offset {off} caused a hard crash on core {core} (it was the only core under test). "
                                    f"Penalty applied: the offset is now {off + 2}.")
        elif a and a["kind"] == "recover" and t >= a["end"]:
            self._advance("crash")
        elif a and a["kind"] == "test" and t >= a["end"]:
            self._finish(a["req"]["outcome"])
        elif a and a["kind"] == "wait" and t >= a["end"]:
            self.log("info", None, "Cooldown over")
            self._advance(None)
        self._tools(t)
        if t - self.last_tel >= 1.0:
            self.last_tel = t
            self._telemetry()
        st = self.state()
        if st != self.state_now:
            self.state_now, self.since_at = st, now_ms()
            self.bump()

    def _tools(self, t):
        if self.tools_ok() or t < self.boot_until or t < self.retry_at or self.net_down:
            return
        for tl in self.tools:
            if tl["state"] in ("missing", "failed"):
                tl.update(state="downloading", progress=0.0, error=None)
                self.bump()
            if tl["state"] != "downloading":
                continue
            tl["progress"] = min(1.0, tl["progress"] + tl["_rate"] * self.rng.uniform(0.6, 1.4) * 0.2)
            if tl["_fail"] and tl["progress"] > 0.6:
                tl.update(state="failed", progress=None, _fail=False,
                          error="sha256 mismatch: got 5d1e04c9…, expected 9a0c77e2…; retrying in 3 s")
                self.retry_at = t + 3.0
                self.log("warn", None, f"{tl['name']} {tl['version']}: {tl['error']}")
            elif tl["progress"] >= 1.0:
                tl.update(state="verified", progress=None)
                self.log("info", None, f"{tl['name']} {tl['version']} downloaded and verified (sha256)")
                if self.tools_ok():
                    self.log("info", None, "All stress tools verified; ready to start a session")
            return  # one download at a time

    def _telemetry(self):
        a = self.act
        stressed, kind, cap = [], None, None
        if self.chk_act:
            stressed, kind = self.chk_act["stressed"], self.chk_act["workload"]["kind"]
        if a and a["kind"] == "test":
            r = a["req"]
            stressed, kind, cap = r["stressed"], r["workload"]["kind"], r["freq_cap_mhz"]
        loaded = [] if kind == "soak" else stressed
        frac = len(loaded) / self.n
        for c in range(self.n):
            if c in loaded:
                top = cap or (self.max_mhz[c] - 30 if len(loaded) == 1 else 5150 - 60 * frac)
                target = top - self.rng.uniform(0, 40)
            else:
                target = self.rng.choice((600.0, 3000.0, 4800.0, self.max_mhz[c]))
            self.mhz[c] += (target - self.mhz[c]) * 0.6
        tctl_target = 44 + (38 * min(1.0, 0.45 + frac) if loaded else 0)
        prev = self.tel
        tctl = (prev["tctl_c"] or 44) + (tctl_target - (prev["tctl_c"] or 44)) * 0.35 + self.rng.uniform(-0.6, 0.6)
        watts = 32 + (35 + 105 * frac if loaded else 0) + self.rng.uniform(-2, 2)
        vcore = (1.28 if len(loaded) == 1 else 1.16) if loaded else 0.95
        if cap:
            vcore -= 0.12
        null = self.a.null_sensors
        self.tel = {"at": now_ms(), "tctl_c": round(tctl, 1),
                    "package_w": None if null else round(watts, 1),
                    "vcore_v": None if null else round(vcore + self.rng.uniform(-0.01, 0.01), 3),
                    "core_mhz": {str(c): round(self.mhz[c], 0) for c in range(self.n)}}
        self.fans.tick(self.tel["tctl_c"])
        self.tel["fans"] = self.fans.telemetry()
        clk = [self.tel["core_mhz"][str(c)] for c in (stressed or range(self.n))]
        self._keep_telemetry({"at": self.tel["at"], "boot_id": self.boot_id, "tctl_c": self.tel["tctl_c"],
                              "tctl_max_c": self.tel["tctl_c"], "package_w": self.tel["package_w"],
                              "vcore_v": self.tel["vcore_v"], "clock_mhz": max(clk) if clk else None,
                              "core_mhz": dict(self.tel["core_mhz"]), "core": stressed[0] if len(stressed) == 1 else None,
                              "fans": [{"id": f["id"], "rpm": f["rpm"], "duty_pct": f["duty_pct"]} for f in self.tel["fans"]]})

    # ----------------------------------------------------------------- telemetry history (GET /api/telemetry)
    def _keep_telemetry(self, row):
        self.tel_rows.append(row)
        span = self.tel_boots.setdefault(row["boot_id"], [row["at"], row["at"]])
        span[1] = row["at"]
        cut = row["at"] - 14 * 86400_000
        while self.tel_rows and self.tel_rows[0]["at"] < cut:
            self.tel_rows.pop(0)

    def _seed_telemetry(self):
        """25 hours of 5 s rows before the mock started: a quiet night, a tuning session, a crash on
        core 3 about 3 h ago (the machine is dark for 2.5 min), then the session again in the
        current boot. The crash leaves its log lines, backdated, at the start of the event log."""
        rng, n, step = random.Random(self.a.seed + 5), self.n, 5000
        self.tel_rows, self.tel_boots = [], {}
        end = now_ms() - 1000
        self.tel_live_from = end  # from here on 1 s rows, as the daemon's memory holds them
        start = end - 25 * 3600_000
        crash_at = end - (3 * 3600 + 600) * 1000
        back_at = crash_at + 150_000
        old_boot = str(uuid.UUID(int=rng.getrandbits(128)))
        tctl, mhz = 42.0, [3000.0] * n
        t = start
        while t < end:
            if crash_at <= t < back_at:
                t = back_at
                tctl = 40.0
                continue
            boot = old_boot if t < crash_at else self.boot_id
            ago = end - t
            session = (ago < 16 * 3600_000 and t < crash_at) or t >= back_at + 600_000
            slot = (t // 1000) % 300  # 4 min of test, 1 min of cooldown
            if session and t < crash_at and crash_at - t < 600_000:
                loaded = [3]  # the fine search on core 3 that ends in the crash
            elif session and slot < 240:
                k = (t // 300_000) % (n + 2)
                loaded = list(range(n)) if k >= n else [int(k)]
            else:
                loaded = []
            frac = len(loaded) / n
            for c in range(n):
                target = (self.max_mhz[c] - 30 if len(loaded) == 1 else 5150 - 60 * frac) if c in loaded else rng.choice((600.0, 3000.0, 4800.0))
                mhz[c] += (target - mhz[c]) * 0.6
            target_t = 44 + (38 * min(1.0, 0.45 + frac) if loaded else 0)
            tctl += (target_t - tctl) * 0.5 + rng.uniform(-0.8, 0.8)
            watts = 32 + (35 + 105 * frac if loaded else 0) + rng.uniform(-3, 3)
            vcore = (1.28 if len(loaded) == 1 else 1.16) if loaded else 0.95
            fans = []
            for h in self.fans.headers:
                duty = float(h["fixed_pct"]) if h["mode"] == "fixed" else max(28.0, min(100.0, 28 + (tctl - 40) * 1.6))
                fans.append({"id": h["id"], "rpm": int(h["_max"] * (0.12 + 0.88 * duty / 100) + rng.uniform(-18, 18)), "duty_pct": round(duty)})
            clk = [mhz[c] for c in (loaded or range(n))]
            self._keep_telemetry({"at": t, "boot_id": boot, "tctl_c": round(tctl, 1),
                                  "tctl_max_c": round(tctl + (rng.uniform(0.5, 3.5) if loaded else rng.uniform(0, 1)), 1),
                                  "package_w": None if self.a.null_sensors else round(watts, 1),
                                  "vcore_v": None if self.a.null_sensors else round(vcore + rng.uniform(-0.01, 0.01), 3),
                                  "clock_mhz": round(max(clk)), "core_mhz": {str(c): round(mhz[c]) for c in range(n)},
                                  "core": loaded[0] if len(loaded) == 1 else None, "fans": fans})
            t += step
        older = [{"id": 0, "session": None, "at": back_at + 40_000, "level": "info", "core": None,
                  "message": f"zencurved 0.1.0 started (boot {self.boot_id[:8]})."},
                 {"id": 0, "session": None, "at": back_at + 45_000, "level": "warn", "core": None,
                  "message": "Recovering from a crash: test 212 (Core 3: fine search at -24) never finished and the machine rebooted."},
                 {"id": 0, "session": None, "at": back_at + 45_000, "level": "error", "core": 3,
                  "message": "The system rebooted. Offset -24 caused a hard crash on core 3 (it was the only core under test). Penalty applied: the offset is now -21."}]
        self.events = older + self.events
        for i, e in enumerate(self.events, 1):
            e["id"] = i
        self.next_event = len(self.events) + 1

    def telemetry_range(self, frm, to, points):
        """GET /api/telemetry: the rows in [frm, to], averaged into at most `points` buckets of one boot each."""
        if self.a.no_telemetry_file:  # memory only, as the daemon without its telemetry file: the last 60 min
            frm = max(frm, now_ms() - 3600_000)
        rows = [r for r in self.tel_rows if frm <= r["at"] <= to]
        native = 5000 if any(r["at"] < self.tel_live_from for r in rows) else 1000
        step = max(native, -(-(to - frm) // points))
        out = rows
        if step > native:
            groups = {}
            for r in rows:
                groups.setdefault(((r["at"] - frm) // step, r["boot_id"]), []).append(r)
            out = []
            for g in groups.values():
                def avg(key, g=g):
                    v = [r[key] for r in g if r[key] is not None]
                    return round(sum(v) / len(v), 3) if v else None
                maxes = [r["tctl_max_c"] for r in g if r["tctl_max_c"] is not None]
                cores = {r["core"] for r in g}
                fans = {}
                for r in g:
                    for f in r["fans"]:
                        fans.setdefault(f["id"], []).append(f)
                out.append({"at": g[0]["at"], "boot_id": g[0]["boot_id"], "tctl_c": avg("tctl_c"),
                            "tctl_max_c": max(maxes) if maxes else None, "package_w": avg("package_w"),
                            "vcore_v": avg("vcore_v"), "clock_mhz": avg("clock_mhz"),
                            "core_mhz": {c: round(sum(r["core_mhz"].get(c, 0) for r in g) / len(g), 1) for c in g[0]["core_mhz"]},
                            "core": cores.pop() if len(cores) == 1 else None,
                            "fans": [{"id": i, "rpm": round(sum(f["rpm"] or 0 for f in fs) / len(fs)),
                                      "duty_pct": round(sum(f["duty_pct"] or 0 for f in fs) / len(fs))} for i, fs in fans.items()]})
            out.sort(key=lambda r: r["at"])
        boots = sorted(({"boot_id": b, "first_at": s[0], "last_at": s[1]} for b, s in self.tel_boots.items()
                        if s[0] <= to and s[1] >= frm), key=lambda b: b["first_at"])
        return {"from": frm, "to": to, "step_ms": step, "persistent": not self.a.no_telemetry_file, "rows": out, "boots": boots}

    # ----------------------------------------------------------------- activities
    def _advance(self, result):
        try:
            item = self.s["script"].send(result)
        except StopIteration:
            self._complete()
            return
        self._start(item)

    def _start(self, item):
        s, t = self.s, time.time()
        kind = item[0]
        for r in s["rows"]:
            r["in_test"] = False
        if kind == "test":
            req = item[1]
            dur = self.real(req["nominal"])
            frac = 1.0 if req["outcome"] == "pass" else self.rng.uniform(0.35, 0.8)
            fail_unit = "5600K" if "5600K" in (req.get("msg") or "") else None
            units = pass_units(req["workload"].get("spec"))
            if fail_unit and units:  # it fails when the pass reaches that unit
                frac = min(1.0, units.index(fail_unit) * pass_seconds(req["workload"]["spec"]) / len(units) / req["nominal"] + 0.01)
            self.act = {"kind": "test", "req": req, "id": self.next_test, "started": t, "started_at": now_ms(),
                        "duration": dur, "end": t + dur * frac, "frac": frac, "unit": fail_unit}
            self.next_test += 1
            for c in req["stressed"]:
                s["rows"][c]["in_test"] = True
        elif kind == "wait":
            # at least 8 s so the UI countdown is visible even at high --speed
            self.act = {"kind": "wait", "reason": item[2], "end": t + max(8.0, self.real(item[1])), "item": item}
            self.log("info", None, item[2])
        else:  # pause / quarantine requested by the tuner
            self._hold(kind, item[1], None)
            return
        self.bump()

    def _hold(self, kind, reason, resume_item):
        s = self.s
        for r in s["rows"]:
            r["in_test"] = False
        self.act = {"kind": kind, "resume": resume_item}
        s["saved_phase"] = s["phase"]
        s["phase"] = {"kind": "paused" if kind == "pause" else "quarantined"}
        s["reason"] = reason
        s["status"], s["status_reason"] = ("paused" if kind == "pause" else "quarantined"), reason
        self.log("info" if kind == "pause" else "error", None, f"Paused: {reason}" if kind == "pause" else reason)

    def _cancel_running(self, why):
        a = self.act
        if a and a["kind"] == "test":
            self._record(a, "cancelled", why)
            return ("test", a["req"])
        if a and a["kind"] == "wait":
            return a["item"]
        return None

    def _record(self, a, verdict, message=None):
        r = a["req"]
        nominal = r["nominal"] if self.ff else (time.time() - a["started"]) * self.a.speed
        for c in r["stressed"]:
            self.s["rows"][c]["tested_s"] = round(self.s["rows"][c]["tested_s"] + nominal)
        # docs/api.md, /api/sessions/{id}: each stressed core's own verdict, and the core the failure or crash was charged to
        cores, blame = r["stressed"], r.get("blame")
        if verdict in ("crash", "interrupted"):
            per_core, blamed = None, cores[0] if verdict == "crash" and len(cores) == 1 else None
        elif len(cores) == 1 or verdict != "fail":
            per_core, blamed = {str(c): verdict for c in cores}, cores[0] if verdict == "fail" and len(cores) == 1 else None
        else:  # a failed test of several cores: the tool names one and stops the others' loads (absent = not judged);
            # `blame` None = the tuner could charge nobody
            named = blame if blame is not None else cores[min(5, len(cores) - 1)]
            per_core, blamed = {str(named): "fail"}, blame
        # what the runner reports of a Prime95 / y-cruncher test: the units of its pass it got through (round L)
        ran = r["nominal"] * a.get("frac", 1.0) if self.ff else (time.time() - a["started"]) * self.a.speed
        cov = coverage_report((r["workload"] or {}).get("spec"), ran, a.get("unit"), failed=verdict in ("fail", "crash")) \
            if r["workload"].get("kind") in ("single", "parallel") else None
        self.s["tests"].append({"id": a["id"], "label": r["label"], "verdict": verdict, "cores": r["stressed"],
                                "co": r["co"], "started_at": a["started_at"],
                                "ended_at": None if verdict in ("crash", "interrupted") else now_ms(), "message": message,
                                "per_core": per_core, "blamed": blamed, "coverage": cov,
                                "coverage_goal": "full_pass" if r.get("cap_s") else "timed"})
        self.s["updated_at"] = now_ms()

    def _finish(self, outcome):
        a = self.act
        r = a["req"]
        verdict = {"pass": "pass", "fail": "fail", "crash": "crash", "thermal": "thermal"}[outcome]
        self._record(a, verdict, r.get("msg") if outcome != "pass" else None)
        if outcome == "crash" and not self.ff:
            for row in self.s["rows"]:
                row["in_test"] = False
            self.act = {"kind": "down", "req": r, "id": a["id"]}
            self.down_until = time.time() + self.a.downtime
            self.bump()  # wakes SSE handlers so they drop their connections
            return
        if outcome == "crash":
            self.log("error", r["stressed"][0], f"The system rebooted. Offset {r['co'].get(r['stressed'][0], 0)} caused a hard crash on core {r['stressed'][0]} (it was the only core under test).")
        self._advance(outcome)

    def _complete(self):
        s = self.s
        unvalidated = s.get("unvalidated")  # finished without validation: values stay provisional
        s["phase"] = {"kind": "complete"}
        s["status"], s["status_reason"] = "completed", unvalidated
        s["completed_at"] = now_ms()  # a test run that fails a sheet value after this contradicts it
        s["reason"] = unvalidated
        for r in s["rows"]:
            r.update(provisional=bool(unvalidated) and r["phase"] != "excluded", in_test=False,
                     current=r["best"] if r["best"] is not None else r["baseline"])
        self.act = {"kind": "complete", "poweroff_at": None}
        if s["poweroff_when_done"] and not self.ff:
            self.act["poweroff_at"] = time.time() + self.a.grace
            self.log("info", None, "Power-off: the session completed with power off when done")
        self.log("info", None, f"Tuning complete: {sum(r['phase'] == 'hardened' for r in s['rows'])} cores confirmed.")
        self.bump()

    # ----------------------------------------------------------------- the tuner script
    def T(self, label, workload, stressed, co, nominal, outcome="pass", cap=None, msg=None, blame=None):
        # docs/api.md: a label is a heading, capital first and no full stop ("Core 2: fine search at -22")
        return ("test", {"label": label[:1].upper() + label[1:], "workload": workload, "stressed": list(stressed),
                         "co": {str(k): v for k, v in co.items()}, "freq_cap_mhz": cap,
                         "nominal": nominal, "outcome": outcome, "msg": msg, "blame": blame})

    def outcome(self, c, off, stage):
        """Hidden truth: each core is stable down to its limit; a few scripted surprises."""
        s = self.s
        unstable = (off - self.limits[c]) * s["cfg"]["direction"] > 0
        if self.n == 8:  # the evidence session: the crash comes in the fine search, so the second core ends on its table value
            if unstable and stage == "fine_search" and not s["crash_done"] and c == s["order"][min(1, self.n - 1)]:
                s["crash_done"] = True
                return "crash"
            unstable_crash = False
        else:
            unstable_crash = unstable
        if stage == "coarse_search" and not s["thermal_done"] and c == s["order"][0] and off == s["cfg"]["start_offset"] + 2 * s["cfg"]["direction"] * s["cfg"]["coarse_step"]:
            s["thermal_done"] = True
            return "thermal"
        if stage == "confirming" and not s["confirm_fail_done"] and c == s["order"][min(2, self.n - 1)]:
            s["confirm_fail_done"] = True
            return "fail"
        if stage == "curve" and c in s["curve_weak"] and (off - self.limits[c] + s["cfg"]["direction"]) * s["cfg"]["direction"] > 0:
            return "fail"  # low on the V/f curve this core tolerates one step less
        if unstable_crash and not s["crash_done"] and c == s["order"][min(1, self.n - 1)]:
            s["crash_done"] = True
            return "crash"
        return "fail" if unstable else "pass"

    def run_core(self, c, off, phase, nominal, spec, spectrum=False, cap=None, stage=None):
        s, row = self.s, self.s["rows"][c]
        row["phase"], row["current"] = phase, off
        # round L: confirm (cap 30 min) and the Prime95 / y-cruncher hardening tiers (cap 45 min) run one full pass;
        # the search stays 60 s. A session from before (`full_pass` False) ran timed slots.
        full = s.get("full_pass", True) and (stage or phase) in ("confirming", "backoff_confirming", "hardening") \
            and not spectrum and pass_units(spec) is not None
        least, cap_s = nominal, max(nominal, (45 if stage == "hardening" else 30) * 60 * (spec.get("torture_minutes") or 1))
        if full:
            nominal = min(max(pass_seconds(spec), nominal), cap_s)
        while True:
            out = self.outcome(c, off, stage or phase)
            unit = None
            # Prime95 AVX2 large fails core 7 a count short of its sustained limit, at FFT 5600K: session 2 passed -31 there
            if out == "pass" and spec.get("fft") == "large" and spec.get("mode") == "avx2" and self._fail_unit(c, {"spec": spec}) \
                    and (off - self._large_limit(c, 0, session=True)) * s["cfg"]["direction"] >= 0:
                out, unit = "fail", "5600K"
            msg = {"fail": f"mprime: FATAL ERROR: Rounding was 0.4999999695, expected less than 0.4. Hardware failure detected running {unit} FFT size"
                   if unit else "mprime: FATAL ERROR: Rounding was 0.5, expected less than 0.4",
                   "thermal": f"Tctl 96.4 °C above {s['cfg']['max_temperature_c']} °C for 3 s",
                   "crash": "Kernel panic - not syncing: Fatal machine check"}.get(out)
            what = {"coarse_search": f"coarse search at {off}", "fine_search": f"fine search at {off}",
                    "backoff_preconfirm": f"backing off, checking {off}", "backoff_confirming": f"backing off, confirming {off}",
                    }.get(phase, f"confirming {off}")
            if stage == "curve":
                what = f"curve point {cap} MHz at {off}"
            elif stage == "hardening":
                what = f"hardening, {spec_label(spec)}{' with varying load' if spectrum else ''}, at {off}"
            self.log("info", c, f"Testing core {c}: {what}")
            if full:
                what += ", one full pass"
            item = self.T(f"core {c}: {what}", {"kind": "single", "spec": spec, "spectrum": spectrum}, [c], {c: off}, nominal, out, cap, msg)
            if full:  # /api/status `test`: `duration_s` the least it runs, `full_pass_cap_s` the most
                item[1].update(least=least, cap_s=cap_s)
            res = yield item
            self._replan_if(res, c)
            if res == "thermal":
                row["thermal_aborts"] += 1
                self.log("warn", c, f"core {c} at offset {off}: stopped at the temperature limit ({row['thermal_aborts']} of 5, 96.4 °C). "
                                    "Cooling down, then the same offset is tested again.")
                res = yield ("wait", max(30.0, s["cfg"]["thermal_cooldown_seconds"] * 8), f"Cooling down after core {c} hit the temperature limit.")
                self._replan_if(res, c)
                continue
            if res == "crash":
                row["crash_count"] += 1
            elif res == "fail":
                self.log("warn", c, f"Core {c} at offset {off}: failed ({msg}).")
            else:
                self.log("info", c, f"Core {c} at offset {off}: passed.")
            return res

    def _replan_if(self, res, c=None):
        """After every yield: a core action may have taken the plan away (docs/api.md)."""
        s = self.s
        gone = c is not None and (s["rows"][c]["phase"] == "excluded" or c in s["retest"])
        if res == "replan" or gone or (c is None and s["replan"]):
            raise Replan()

    def tune_core(self, c):
        s = self.s
        cfg, row = s["cfg"], s["rows"][c]
        d, base = cfg["direction"], s["base_spec"]
        off, fail_at = cfg["start_offset"], None
        if c in s["retest"]:  # the search starts again at the chosen offset
            off = s["retest"].pop(c) - d * cfg["coarse_step"]
            if (off - row["baseline"]) * d < 0:
                off = row["baseline"]
        while True:
            nxt = off + d * cfg["coarse_step"]
            if (nxt - cfg["max_offset"]) * d > 0:
                nxt = cfg["max_offset"]
            if nxt == off:
                break
            res = yield from self.run_core(c, nxt, "coarse_search", cfg["search_duration_seconds"], base)
            if res == "pass":
                off = row["best"] = nxt
                continue
            fail_at = nxt
            if res == "crash":
                fail_at = nxt - d * cfg["crash_penalty_steps"] * cfg["fine_step"]
                self.log("warn", c, f"Resumed after a crash blamed on core {c}.")
            break
        if fail_at is not None:
            o = off + d * cfg["fine_step"]
            while (fail_at - o) * d > 0:
                res = yield from self.run_core(c, o, "fine_search", cfg["search_duration_seconds"], base)
                if res != "pass":
                    break
                off = row["best"] = o
                o += d * cfg["fine_step"]
        row["phase"], row["current"] = "settled", off
        if row["best"] is None:
            row["best"] = off
        res = yield from self.run_core(c, off, "confirming", cfg["confirm_duration_seconds"], base)
        while res != "pass":
            row["phase"] = "failed_confirm"
            off -= d * cfg["fine_step"]
            if d < 0 and off > max(row["baseline"], 0):  # unstable at its floor (0 or above): more voltage than stock, +2 at a time
                floor = max(row["baseline"], 0)
                if not cfg["allow_positive"] or floor + 2 > cfg["max_positive_offset"]:
                    row["positive_exhausted"], off = True, floor
                    row["best"], row["note"] = off, core_note(row, cfg)
                    self.log("warn", c, f"Core {c} is unstable even at {signed(floor)}, the most voltage positive offsets may give.")
                    break
                off = row["baseline"] = floor + 2
                self.log("warn", c, f"Core {c} is unstable at {signed(floor)}{' (stock)' if floor == 0 else ''}: it needs more voltage "
                                    f"than stock, so it is tested at {signed(off)} next (up to {signed(cfg['max_positive_offset'])}).")
            else:
                self.log("info", c, f"Backed off core {c}: offset {signed(off)} (was {signed(off + d * cfg['fine_step'])}).")
            nominal = cfg["search_duration_seconds"] * cfg["backoff_preconfirm_multiplier"]
            res = yield from self.run_core(c, off, "backoff_preconfirm", nominal, base)
            if res == "pass":
                res = yield from self.run_core(c, off, "backoff_confirming", cfg["confirm_duration_seconds"], base)
            row["best"] = off
            row["note"] = core_note(row, cfg)
            s["validation_dirty"] = s["validated_once"]
        row["phase"] = "confirmed"
        self.log("info", None, "Moving 1 confirmed core on to hardening.")
        i = 0
        tiers = cfg["hardening_tiers"]
        while i < len(tiers):
            t = tiers[i]
            row["hardening_tier"] = i
            spec = tier_spec(t)
            curve = t.get("profile") == "curve"
            cap = (self.max_mhz[c] - 1250) // 50 * 50 if curve else None
            res = yield from self.run_core(c, off, "hardening_t1" if i % 2 == 0 else "hardening_t2",
                                           cfg["confirm_duration_seconds"], spec,
                                           spectrum=t.get("profile") == "spectrum", cap=cap,
                                           stage="curve" if curve else "hardening")
            if res == "pass":
                i += 1
                continue
            off -= d * cfg["fine_step"]
            row["best"] = off
            self.log("info", c, f"Backed off core {c}: offset {off} (was {off + d * cfg['fine_step']}).")
        row.update(phase="hardened", hardening_tier=None, current=off)

    def validation(self):
        s = self.s
        cfg, rows, order = s["cfg"], s["rows"], s["order"]
        base = s["base_spec"]
        stages = [1, 2, 3] + [n for n, k in ((4, "validate_transitions"), (5, "validate_spectrum"),
                                             (6, "validate_memory"), (7, "validate_soak")) if cfg[k]]
        vd = cfg["validate_duration_seconds"]
        while True:
            s["val_attempts"] += 1
            clean = True
            for index, stage in enumerate(stages, 1):
                s["phase"] = {"kind": "validating", "stage": stage, "of": len(stages), "index": index}
                # an excluded core is still stressed in all-core stages, at its baseline
                live = {c: rows[c]["best"] if rows[c]["best"] is not None else rows[c]["baseline"] for c in order}
                active = [c for c in order if rows[c]["phase"] != "excluded"]
                for c in order:
                    rows[c]["current"] = live[c]
                if stage in (1, 5):
                    spectrum = stage == 5
                    for c in active:
                        nominal = cfg["spectrum_slot_seconds"] + 15 if spectrum else vd
                        self.log("info", c, f"Validation stage {stage} ({len(active)} cores): core {c} "
                                            + (f"under varying load at {live[c]} (bursts, transitions and idle, all offsets applied)." if spectrum
                                               else f"at offset {live[c]} with all offsets applied."))
                        res = yield self.T(f"validation stage {stage}: core {c} at {live[c]}{', varying load' if spectrum else ''}",
                                           {"kind": "single", "spec": base, "spectrum": spectrum}, [c], live, nominal)
                        self._replan_if(res)
                elif stage == 2:
                    fail = s["val_attempts"] == 1
                    self.log("info", None, f"Validation stage 2: all {len(order)} cores loaded at the same time.")
                    res = yield self.T("validation stage 2: sustained load, all cores",
                                       {"kind": "parallel", "spec": base}, order, live, vd, "fail" if fail else "pass",
                                       msg="mprime worker 5: FATAL ERROR: Rounding was 0.5 (no MCE, not attributable)")
                    self._replan_if(res)
                    if res != "pass":
                        clean = False
                        yield from self.hunt(live, active)
                        break
                elif stage == 3:
                    halves = (order[0::2], order[1::2]) if len(order) > 1 else (order,)
                    for name, half in zip("AB", halves):
                        self.log("info", None, f"Validation stage 3, half {name}: cores {', '.join(map(str, half))} loaded at the same time, the other half idle at their offsets.")
                        res = yield self.T(f"validation stage 3: sustained load, cores {', '.join(map(str, half))}, the others idle",
                                           {"kind": "parallel", "spec": base}, half, live, vd)
                        self._replan_if(res)
                elif stage == 4:
                    self.log("info", None, f"Validation stage 4: rapid load/idle transitions on {len(order)} cores.")
                    res = yield self.T("validation stage 4: load/idle transitions, all cores",
                                       {"kind": "transitions", "spec": base}, order, live, vd)
                    self._replan_if(res)
                elif stage == 6:
                    self.log("info", None, f"Validation stage 6: memory load on all {len(order)} cores at the same time.")
                    # Once, the memory load finds an error on the first core: the tool names it, so the tuner charges it,
                    # backs it off one step and validates again (no crash hunt: the culprit is known).
                    weak = active[0] if active and not s.get("memory_fail_done") else None
                    res = yield self.T("validation stage 6: memory load, all cores",
                                       {"kind": "memory", "mb_per_core": 1024}, order, live, vd, "pass" if weak is None else "fail",
                                       msg=None if weak is None else f"stressapptest: miscompare on CPU {weak}", blame=weak)
                    self._replan_if(res)
                    if res != "pass" and weak is not None:
                        s["memory_fail_done"] = True
                        clean = False
                        rows[weak]["best"] -= cfg["direction"] * cfg["fine_step"]
                        rows[weak]["current"] = rows[weak]["best"]
                        s["validation_dirty"] = True
                        self.log("error", weak, f"Validation stage 6 failed: the memory load found an error on core {weak} at {live[weak]}.")
                        self.log("info", weak, f"Backed off core {weak}: offset {rows[weak]['best']} (was {live[weak]}).")
                        break
                elif stage == 7:
                    self.log("info", None, f"Validation stage 7: soak. Watching for hardware errors for {cfg['soak_duration_seconds']} s with no synthetic load.")
                    res = yield self.T("validation stage 7: soak, no synthetic load, watching for hardware errors",
                                       {"kind": "soak"}, order, live, cfg["soak_duration_seconds"])
                    self._replan_if(res)
                self.log("info", None, f"Validation stage {stage} passed.")
            if clean:
                s["validation_dirty"] = False
                self.log("info", None, "All validation stages passed in one clean pass.")
                return

    def hunt(self, live, active):
        s = self.s
        cfg, rows, order = s["cfg"], s["rows"], s["order"]
        s["phase"] = {"kind": "hunting"}
        culprit = active[min(3, len(active) - 1)]
        self.log("warn", None, "Validation stage 2 failed and no core could be blamed. Crash hunt: each core in turn at its offset, all other cores at stock.")
        for c in active:
            out = "fail" if c == culprit else "pass"
            co = {k: (live[k] if k == c else 0) for k in order}
            self.log("info", c, f"Crash hunt: core {c} at {live[c]}, all other cores at stock.")
            res = yield self.T(f"crash hunt: core {c} at {live[c]}, the other cores at stock",
                               {"kind": "single", "spec": s["base_spec"], "spectrum": True}, [c], co,
                               cfg["hunt_slot_seconds"] + 15, out, msg="mprime: FATAL ERROR: Rounding was 0.5")
            self._replan_if(res)
            if res != "pass":
                rows[c]["best"] -= cfg["direction"] * cfg["fine_step"]
                rows[c]["current"] = rows[c]["best"]
                s["validation_dirty"] = True
                self.log("error", c, f"Crash hunt: core {c} failed alone at {live[c]}. Culprit found.")
                self.log("info", c, f"Backed off core {c}: offset {rows[c]['best']} (was {live[c]}).")
                return
        self.log("warn", None, "The crash hunt found no culprit. Validation runs again.")

    def script(self):
        s = self.s
        cfg, order = s["cfg"], s["order"]
        s["phase"] = {"kind": "preflight"}
        stock = {c: 0 for c in order}
        rows = s["rows"]
        # Once per machine: with a stock check on record, the preflight and the stock benchmark are skipped.
        proven = cfg["preflight"] and self.stock_check is not None
        if proven:
            self.log("info", None, "Stock check skipped: it passed before on this machine at the same settings. "
                                   "Settings, Session & power can force it again.")
            s["bench"]["stock"] = copy.deepcopy(self.stock_check["bench"]) if cfg["benchmark"] else None
        else:
            yield from self.stock_stage(stock)
        while True:
            s["replan"] = False
            try:
                s["phase"] = {"kind": "searching"}
                while True:
                    c = next((c for c in order if rows[c]["phase"] not in ("hardened", "excluded")), None)
                    if c is None:
                        break
                    yield from self.tune_core(c)
                if not cfg["auto_validate"]:
                    self.log("warn", None, "Validation is switched off in the settings: tuning completes, but every value stays provisional "
                                           "until it has passed the validation stages.")
                    s["unvalidated"] = "Validation is switched off in the settings, so these values were never tested together."
                    return
                s["validated_once"] = True
                yield from self.validation()
                if cfg["benchmark"]:
                    yield from self.tuned_stage()
                return
            except Replan:
                self.log("info", None, "The plan was rebuilt after a change to a core.")

    def stock_stage(self, stock):
        """Preflight, then the stock benchmark: what `machine.stock_check` remembers once it passed."""
        s = self.s
        cfg, order = s["cfg"], s["order"]
        if not cfg["preflight"]:
            if cfg["benchmark"]:
                yield from self.bench_stage("stock", stock)
            return
        self.log("info", None, "Preflight: checking that the system is stable at stock Curve Optimizer settings before tuning.")
        while True:
            fail = self.preflight_fail
            self.log("info", None, f"Preflight 1 of 2: memory stress on all {len(order)} cores at their baseline offsets.")
            res = yield self.T("preflight 1 of 2: memory stress, all cores at baseline offsets",
                               {"kind": "memory", "mb_per_core": 1024}, order, stock, 120,
                               "fail" if fail else "pass", msg="stressapptest: 3 miscompares at stock settings")
            if res == "pass":
                break
            if res == "replan":
                continue
            self.preflight_fail = False
            yield ("pause", "The system is unstable at stock Curve Optimizer settings (stressapptest: 3 miscompares at stock settings). "
                            "Fix the memory profile (EXPO/XMP) or other overclocks first, then resume; the check runs again.")
            s["phase"] = {"kind": "preflight"}
        self.log("info", None, "Preflight 1 of 2 passed: memory is stable at stock settings.")
        yield self.T(f"preflight 2 of 2: CPU stress, {spec_label(s['base_spec'])}, all cores at baseline offsets",
                     {"kind": "parallel", "spec": s["base_spec"]}, order, stock, 120)
        self.log("info", None, "Preflight passed: the system is stable at stock settings.")
        if cfg["benchmark"]:
            yield from self.bench_stage("stock", stock)
        self.stock_check = {"passed_at": now_ms(), "bench": copy.deepcopy(s["bench"]["stock"])}

    def new_session(self, cfg):
        sid = self.next_session
        self.next_session += 1
        order = sorted(c for c in (cfg["cores_to_test"] or range(self.n)) if c < self.n) or list(range(self.n))
        rng = random.Random(self.a.seed * 1000 + sid)
        self.limits = {c: rng.randint(-46, -14) for c in range(self.n)}
        self.limits[order[-1]] = -8  # one weak core
        if self.n == 8:
            self.limits = dict(EVIDENCE_LIMITS)
        elif len(order) > 3:  # the last core is the one that slows its clock, the one before it the weak one
            self.limits[order[-1]], self.limits[order[-2]] = -32, -8
        if self.a.limits:  # another machine's stability limits, one per core (README previews, demos)
            self.limits = dict(enumerate(self.a.limits))
        if self.a.positive_core is not None and 0 <= self.a.positive_core < self.n:
            self.limits[self.a.positive_core] = 4  # unstable at 0: it needs +4
        rows = [{"core": c, "phase": "not_started", "current": 0, "best": None, "baseline": 0, "provisional": True,
                 "in_test": False, "crash_count": 0, "thermal_aborts": 0, "tested_s": 0, "hardening_tier": None, "note": None}
                for c in range(self.n)]
        rec = {"id": sid, "machine": self.machine_id, "created_at": now_ms(), "updated_at": now_ms(), "status": "running", "status_reason": None,
               "cpu_model": CPU_MODELS.get(self.n), "bios_version": "3854", "cores_done": 0, "cores_total": len(order),
               "cfg": cfg, "phase": {"kind": "preflight"}, "reason": None, "validation_dirty": False,
               "poweroff_when_done": False, "retest": {}, "replan": False, "val_attempts": 0,
               # `margin_steps` in fine steps as configured; `margin` the same in counts, the unit of /api/results
               "bench": {"stock": None, "tuned": None, "margin_steps": cfg["bench_margin_steps"],
                         "margin": cfg["bench_margin_steps"] * cfg["fine_step"]},
               "rows": rows, "tests": [], "order": order, "validated_once": False,
               "base_spec": {"backend": cfg["backend"], "mode": cfg["stress_mode"], "fft": cfg["fft_preset"]},
               "thermal_done": False, "crash_done": False, "confirm_fail_done": False,
               "curve_weak": set(order[3::4])}
        self.sessions.append(rec)
        self.s = rec
        self.log("info", None, f"Tuning started: {len(order)} cores, coarse step {cfg['coarse_step']}, fine step {cfg['fine_step']}.")
        rec["script"] = self.script()
        self._advance(None)
        return sid

    # ----------------------------------------------------------------- owner actions
    def start(self, body):
        if self.power_at:
            raise ApiError(409, f"a {self.power_at[0]} is under way")
        if self.undecided:
            raise ApiError(409, "answer first whether this is the same CPU (POST /api/machine)")
        if self.error_reason:
            raise ApiError(412, self.error_reason)
        if self.s and self.s["status"] in ("running", "paused", "quarantined"):
            raise ApiError(409, f"session {self.s['id']} is active; stop it first")
        if not self.tools_ok():
            missing = ", ".join(f"{t['name']} ({t['state']})" for t in self.tools if t["state"] != "verified")
            raise ApiError(412, f"stress tools are not verified yet: {missing}")
        cfg = self.config
        if isinstance(body, dict) and body.get("config") is not None:
            cfg, _ = read_config(body["config"])
            errors = validate(cfg)
            if errors:
                raise ApiError(400, "invalid config", {"errors": errors})
        return {"session_id": self.new_session(copy.deepcopy(cfg))}

    def pause(self, who=WHO, reason=None):
        if not self.s or not self.act or self.act["kind"] not in ("test", "wait"):
            raise ApiError(409, "nothing is running")
        item = self._cancel_running("no verdict, the step will be run again")
        self._hold("pause", reason or "Paused by the owner.", item)
        return {}

    def resume(self, who=WHO):
        if self.power_at:
            raise ApiError(409, f"a {self.power_at[0]} is under way")
        if self.undecided:
            raise ApiError(409, "answer first whether this is the same CPU (POST /api/machine)")
        if not self.s or not self.act or self.act["kind"] not in ("pause", "quarantine"):
            raise ApiError(409, "the session is not paused or quarantined")
        self.fans.clear_stalled()
        s, item = self.s, self.act["resume"]
        s["phase"], s["reason"] = s["saved_phase"], None
        s["status"], s["status_reason"] = "running", None
        self.log("info", None, "Tuning resumed.")
        if item == "replan":
            self._advance("replan")
        elif item:
            self._start(item)
        else:
            self._advance(None)
        return {}

    def stop(self, who=WHO):
        if not self.s or self.s["status"] not in ("running", "paused", "quarantined"):
            raise ApiError(409, "no active session")
        s = self.s
        self._cancel_running("the session was stopped")
        s["status"], s["status_reason"] = "stopped", "Stopped by the owner."
        s["cores_done"] = sum(r["phase"] == "hardened" for r in s["rows"])
        for r in s["rows"]:
            r.update(in_test=False, current=r["baseline"])
        self.log("warn", None, "Stopped by the owner. All cores are back at stock (offset 0).")
        self.act = None  # like zencurved: the stopped session stays in status for display
        self.bump()
        return {}

    def core_action(self, core, body, who):
        s, st = self.s, self.state()
        if not s or s["status"] == "stopped" or st not in ("running", "waiting", "paused"):
            raise ApiError(409, "core actions need a running, waiting or paused session")
        if not 0 <= core < self.n:
            raise ApiError(404, f"core {core} does not exist")
        action = body.get("action") if isinstance(body, dict) else None
        row, cfg = s["rows"][core], s["cfg"]
        if action == "exclude":
            if row["phase"] == "excluded":
                raise ApiError(409, f"core {core} is excluded already")
            if sum(s["rows"][c]["phase"] != "excluded" for c in s["order"]) <= 1 and core in s["order"]:
                raise ApiError(409, f"core {core} is the last core that is not excluded")
            row.update(phase="excluded", current=row["baseline"], best=None, provisional=False, hardening_tier=None)
            s["retest"].pop(core, None)
            told = f"Core {core} excluded from {who}: back at its baseline, out of the session"
        elif action == "include":
            if row["phase"] != "excluded":
                raise ApiError(409, f"core {core} is not excluded")
            row.update(phase="not_started", provisional=True)
            told = f"Core {core} included again from {who}"
        elif action == "retest":
            if row["phase"] == "excluded":
                raise ApiError(409, f"core {core} is excluded; include it first")
            frm = body.get("from")
            lo, hi = sorted((cfg["max_offset"], row["baseline"]))
            if not is_int(frm) or not lo <= frm <= hi:
                raise ApiError(400, f"from must be an integer between {lo} and {hi}")
            row.update(phase="not_started", current=row["baseline"], best=None, hardening_tier=None, tested_s=0)
            s["retest"][core] = frm
            told = f"Core {core} retest from {frm} requested from {who}; its search starts again"
        else:
            raise ApiError(400, "action must be exclude, include or retest")
        for r in s["rows"]:
            if r["phase"] != "excluded":
                r["provisional"] = True
        if s["validated_once"]:
            s["validation_dirty"] = True
        self.log("warn", core, f"{told}. Results are provisional until a full clean validation pass")
        a = self.act
        validating = (s.get("saved_phase") if a and a["kind"] == "pause" else s["phase"]).get("kind") in ("validating", "hunting")
        if a and a["kind"] == "test" and core in a["req"]["stressed"]:
            self._record(a, "cancelled", f"core {core} {action} from {who}")
            self._advance("replan")
        elif a and a["kind"] == "pause":
            item = a["resume"]
            if validating or (item and item != "replan" and item[0] == "test" and core in item[1]["stressed"]):
                a["resume"] = "replan"
        elif validating:
            s["replan"] = True
        self.bump()
        return {}

    def options(self, body, who):
        s, a = self.s, self.act
        value = body.get("poweroff_when_done") if isinstance(body, dict) else None
        if not isinstance(value, bool):
            raise ApiError(400, "poweroff_when_done must be true or false")
        grace = bool(a and a["kind"] == "complete" and a.get("poweroff_at"))
        if not s or s["status"] == "stopped" or not (grace or self.state() in ("running", "waiting", "paused")):
            raise ApiError(409, "session options need a running, waiting or paused session")
        s["poweroff_when_done"] = value
        if grace and not value:
            a["poweroff_at"] = None
            self.log("info", None, f"Power off cancelled from {who}; the machine stays on")
        else:
            self.log("info", None, f"Power off when finished turned {'on' if value else 'off'} from {who}")
        self.bump()
        return {"poweroff_when_done": value}

    def power(self, body, who):
        action = body.get("action") if isinstance(body, dict) else None
        if action not in ("reboot", "poweroff", "firmware"):
            raise ApiError(400, "action must be reboot, poweroff or firmware")
        if action == "firmware" and self.a.no_firmware_setup:
            raise ApiError(409, "This PC's firmware cannot be asked to open its setup at the next start.")
        if self.state() == "starting":
            raise ApiError(409, "the daemon is still starting")
        if self.power_at:
            raise ApiError(409, f"a {self.power_at[0]} is under way already")
        word = {"reboot": "Reboot", "poweroff": "Power-off", "firmware": "Restart into BIOS"}[action]
        if self.chk:  # a power action stops a run first: the cores are restored before the machine goes down
            self.check_stop(who, f"Stopped for the {word.lower()} requested from {who}.")
        if self.s and self.act and self.act["kind"] in ("test", "wait"):
            self.pause(who, f"{word} requested from {who}.")
        if self.act and self.act["kind"] == "complete":
            self.act["poweroff_at"] = None
        self.log("info", None, f"{word} requested from {who}.")
        self.power_at = (action, time.time() + 1.5)
        self.bump()
        return {}

    # ----------------------------------------------------------------- dev jumps
    def jump(self, to):
        def reset(fresh_tools=False):
            if self.s and self.s["status"] in ("running", "paused", "quarantined"):
                self.s["status"], self.s["status_reason"] = "stopped", "Stopped by the owner."
            self.s, self.act, self.error_reason, self.down_until = None, None, None, 0.0
            if self.chk:
                self.check_stop(WHO)
            self.chk_down = None
            self.boot_until = 0.0
            self.undecided = False
            self.fans.blind = set()
            for h in self.fans.headers:
                h.update(_stuck=False, stalled=False, failsafe=False, _zero=None, _blind=None)
            if not fresh_tools:
                self.verify_tools()

        def ff(pred, limit=200000):
            self.ff = True
            try:
                for _ in range(limit):
                    a = self.act
                    if pred() or not a:
                        return
                    if a["kind"] == "test":
                        self._finish(a["req"]["outcome"])
                    elif a["kind"] == "wait":
                        self._advance(None)
                    else:
                        return
            finally:
                self.ff = False

        rows = lambda: self.s["rows"] if self.s else []
        phase = lambda: (self.s or {}).get("phase", {}).get("kind")
        self.net_down = False
        if to.startswith("check") or to.startswith("recheck") or to.startswith("validate"):  # test runs: on a completed session
            # round L: the owner's session 1 as it was (core 7 on −30 on the sheet, no clock check), where Prime95 AVX2 large
            # fails core 7 at its sheet value
            evidence = to.startswith("validate") or "contradicted" in to or "full_pass" in to
            self.jump("complete_nostretch" if evidence else "complete")
            self.checks = self.checks[-1:]  # the one seeded run stays as history
            sheet = {str(c): v for c, v in self.sheet_values(self.s).items()}
            zen = {"kind": "stress", "spec": {"backend": "zencurve", "mode": "avx2", "fft": "small"}, "shape": "sustained"}
            large = {"kind": "stress", "spec": {"backend": "mprime", "mode": "avx2", "fft": "large"}, "shape": "sustained"}
            # values every load passes: a count short of every burst limit, and core 7 where Prime95 AVX2 large holds
            passing = {str(c): (BURST_LIMITS[c] if self.n == 8 else -10) + 1 for c in range(self.n)}
            if self.n == 8:
                passing["7"] = -28
            ask = {"co": sheet, "mode": "each", "workload": zen, "minutes": 5}
            weak = self.n - 2

            def run(body, until=None):
                """Runs a check to its end (or until `until()`), without the wall-clock wait."""
                self.check_start(body)
                for _ in range(1000):
                    if not self.chk_act or (until and until()):
                        break
                    self.chk_act["end"] = 0.0
                    self._check_tick(time.time())
                if self.chk_down:
                    self.down_until = 0.0
                    self._check_tick(time.time())
                    self.boot_until = 0.0

            if to == "checks_none":
                self.checks = []
            elif to == "check_running":  # a third of the way: a pass, the failing core, then the rest live
                run(ask, lambda: self.chk_act["i"] >= min(4, self.n - 1))
            elif to == "check_crashed":
                run(ask)
            elif to == "check_failed":
                run({**ask, "co": {**sheet, str(weak): 0}})
            elif to == "check_passed":
                run({**ask, "workload": {**zen, "spec": {**zen["spec"], "backend": "mprime"}}})
            elif to == "check_together":
                run({**ask, "mode": "together", "co": {**sheet, str(weak): 0}, "minutes": 30})
            elif to == "check_error":  # a thermal stop on one core: the step ends in error, the others still run
                run({**ask, "workload": {**zen, "spec": {**zen["spec"], "backend": "mprime"}}})
                rec = self.checks[0]
                rec["steps"][min(2, self.n - 1)].update(state="error", ran_s=41.0, message="Stopped: the CPU reached 96.0 °C, above the limit of 95 °C.")
                rec.update(state="error", reason=f"Core {min(2, self.n - 1)} could not be tested: the CPU got too hot.")
            elif to == "recheck_running":  # past the full passes, the cores alone: core 3 failed already
                run({"preset": "recheck"}, lambda: self.chk["steps"][self.chk_act["i"]].get("role") == "alone"
                    and self.chk["steps"][self.chk_act["i"]]["core"] >= min(4, self.n - 1))
            elif to == "recheck_control":  # cores 3 and 6 failed alone; the Prime95 control of core 3 runs
                run({"preset": "recheck", "co": {str(weak): 0}}, lambda: (self.chk["steps"][self.chk_act["i"]].get("role") == "control"))
            elif to == "recheck_failed":  # cores 3 and 6 fail under zencurve's load and pass under Prime95
                run({"preset": "recheck", "co": {str(weak): 0}})
            elif to == "recheck_crashed":  # the sheet as it is: core 3 fails, core 6 crashes the machine
                run({"preset": "recheck"})
            elif to in ("recheck_error", "recheck_error_alone"):  # as recheck_passed, but core 0's step alone has no result
                self.inconclusive = 0
                try:
                    run({"preset": "recheck", "co": passing})
                finally:
                    self.inconclusive = None
                if to == "recheck_error_alone":  # as recorded before round K: a core without a result kept the cores apart
                    self.checks[0]["steps"] = [s for s in self.checks[0]["steps"] if s.get("role") == "alone"]
            elif to == "recheck_passed":  # values a count short of every burst limit: alone and together pass
                run({"preset": "recheck", "co": passing})
            elif to == "recheck_together":  # as recheck_passed, stopped once all cores together run
                run({"preset": "recheck", "co": passing}, lambda: self.chk["steps"][self.chk_act["i"]].get("role") == "together")
            elif to == "recheck_pair":  # as recheck_passed, stopped once the best-rated pair runs
                run({"preset": "recheck", "co": passing}, lambda: self.chk["steps"][self.chk_act["i"]].get("role") == "pair")
            # ---- round L
            elif to == "recheck_full_pass_running":  # the full pass of core 2 under way
                run({"preset": "recheck", "co": {str(weak): 0}}, lambda: self.chk["steps"][self.chk_act["i"]].get("role") == "full_pass"
                    and self.chk["steps"][self.chk_act["i"]]["core"] >= min(2, self.n - 1))
            elif to == "recheck_full_pass":  # core 7 fails its full pass at FFT 5600K; cores 3 and 6 fail alone, their controls pass
                run({"preset": "recheck", "co": {str(weak): 0}})
            elif to in ("check_contradicted", "check_contradicted_many", "validate_again_running", "validated_again"):
                # the owner's run 11: Prime95 AVX2 large with bursts, 30 min per core, the others idle at their offsets,
                # High performance: core 7 fails at its sheet value −30, at FFT 5600K. Charged to core 7 alone, it caps its
                # value: one count short of it (−29), the sheet 2 counts from there (−27), the session complete and final.
                run({"cores": list(range(self.n)), "co": sheet, "mode": "each", "keep_others": True, "minutes": 30,
                     "workload": {**large, "shape": "spectrum"}, "power_plan": "high_performance"})
                if to == "check_contradicted_many":
                    # failures no single core is charged with cap nothing: they make the values they ran at not final.
                    # zencurve bursts on every core but 6 together at the (capped) sheet: the tool names core 3; then cores
                    # 5 and 6 together: the machine crashes and no core is named.
                    sheet = {str(c): v for c, v in self.sheet_values(self.s).items()}
                    run({**ask, "cores": [c for c in range(self.n) if c != weak], "co": sheet, "mode": "together"})
                    run({**ask, "cores": [weak - 1, weak], "co": sheet, "mode": "together"})
                elif to != "check_contradicted":
                    self.validate_again()
                    if to == "validate_again_running":  # core 7 backing off under Prime95 AVX2 large, from session 1's −32
                        ff(lambda: self.act["kind"] == "test" and self.act["req"]["stressed"] == [7] and "AVX2 large" in self.act["req"]["label"]
                           and self.act["req"]["co"].get("7") == -32)
                    else:
                        ff(lambda: False)
            elif to == "check_full_pass_running":  # one full pass of Prime95 AVX2 large per core, core 1 under way
                run({"cores": [0, 1, 2], "co": sheet, "mode": "each", "minutes": 5, "workload": large, "coverage": "full_pass",
                     "power_plan": "high_performance"}, lambda: self.chk_act["i"] >= 1)
            elif to in ("check_full_pass", "check_full_pass_capped"):  # cores 5 and 6 pass one full pass, core 7 fails at FFT 5600K
                run({"cores": [5, 6, 7][:self.n], "co": sheet, "mode": "each", "minutes": 5, "workload": large, "coverage": "full_pass",
                     "power_plan": "high_performance"})
                if to == "check_full_pass_capped":  # as if core 5's pass had taken longer than 45 min: no full pass at the cap
                    st = self.checks[0]["steps"][0]
                    units = FFT_UNITS["large"]
                    st.update(ran_s=2700.0, coverage={"units_done": units[:17], "full_pass": False, "last_unit": units[17]})
            elif to == "check_bench":  # the benchmark of every core at the sheet's values
                run({"co": sheet, "mode": "each", "workload": {"kind": "bench"}, "power_plan": "balanced"})
            elif to == "check_curve_shaper":  # the Curve Shaper check, run to its verdict (`--curve-shaper`)
                run({"preset": "curve_shaper"})
            else:
                raise ApiError(400, f"unknown jump target {to!r}; the check targets are checks_none, check_running, check_crashed, "
                                    "check_failed, check_passed, check_together, check_error, recheck_running, recheck_control, "
                                    "recheck_failed, recheck_crashed, recheck_passed, recheck_error, recheck_error_alone, recheck_together, "
                                    "recheck_pair, check_bench, check_curve_shaper, check_contradicted, check_contradicted_many, "
                                    "check_full_pass_running, check_full_pass, check_full_pass_capped, recheck_full_pass, "
                                    "recheck_full_pass_running, validate_again_running, validated_again")
            self.state_now = None
            self.bump()
            return {"jumped": to}
        if to == "boot":
            reset(True)
            self.boot(fresh=True)
        elif to == "fetching_tools":
            reset(True)
            self.boot(fresh=True)
            self.boot_until = 0.0
        elif to == "no_network":  # no default route yet: the tools wait, nothing fails, nothing warns
            reset(True)
            self.boot(fresh=True)
            self.boot_until = 0.0
            self.net_down = True
            for tl in self.tools:
                if tl["state"] != "verified":
                    tl.update(state="waiting_for_network", progress=None, error=None)
        elif to == "idle":
            reset()
        elif to == "error":
            reset()
            self.error_reason = ("Secure Boot is on, and with it the kernel blocks the access to the CPU that tuning needs. "
                                 "Turn Secure Boot off in the BIOS.")
            self.log("error", None, self.error_reason)
        elif to == "paused":
            reset()
            self.preflight_fail = True
            self.stock_check = None  # a failed stock check: it has to run
            self.new_session(copy.deepcopy(self.config))
            ff(lambda: self.act["kind"] == "pause")
        elif to == "foreign":  # a session this machine cannot load: stopped, phase null, no cores
            reset()
            sid = self.next_session
            self.next_session += 1
            self.s = {"id": sid, "machine": self.machine_id, "created_at": now_ms() - 86400000, "updated_at": now_ms() - 80000000, "status": "stopped",
                      "status_reason": "This session was saved on another machine (Ryzen 9 7950X, board B650E-F): it cannot continue here.",
                      "cpu_model": "AMD Ryzen 9 7950X 16-Core Processor", "bios_version": "1654", "cores_done": None,
                      "cores_total": None, "phase": None, "reason": None, "validation_dirty": False,
                      "poweroff_when_done": False, "rows": [], "tests": [], "order": []}
            self.sessions.append(self.s)
        else:
            preds = {
                "preflight": lambda: True,
                "bench_stock": lambda: self.act["kind"] == "test" and self.act["req"]["workload"]["kind"] == "bench"
                and len(self.act["req"]["stressed"]) == 1 and self.act["req"]["stressed"][0] >= min(2, self.n - 1),
                "bench_tuned": lambda: phase() == "validating" and self.act["kind"] == "test" and self.act["req"]["workload"]["kind"] == "bench"
                and len(self.act["req"]["stressed"]) == 1 and self.act["req"]["stressed"][0] >= min(2, self.n - 1),
                "complete_nobench": lambda: False,
                "complete_oneoff": lambda: False,
                "complete_nostretch": lambda: False,
                "complete_owner_crashes": lambda: False,
                "clock_check": lambda: self.act["kind"] == "test" and self.act["req"]["label"].startswith("Clock check")
                and len(self.s["perf"][self.act["req"]["stressed"][0]]["clock_check"]) == 2,
                "search": lambda: sum(r["phase"] == "hardened" for r in rows()) >= min(2, self.n - 1)
                and any(r["phase"] == "fine_search" for r in rows()),
                "backoff": lambda: any(r["phase"].startswith("backoff") for r in rows()),
                "waiting": lambda: self.act["kind"] == "wait",
                "curve": lambda: self.act["kind"] == "test" and self.act["req"]["freq_cap_mhz"] is not None,
                "validating": lambda: phase() == "validating" and self.s["phase"]["stage"] >= 4,
                # the first pass's all-core stage 2, before anything made validation start over
                "validating_first": lambda: phase() == "validating" and self.s["phase"]["stage"] == 2 and not self.s["validation_dirty"],
                "hunting": lambda: phase() == "hunting",
                "complete": lambda: False,
                "complete_unvalidated": lambda: False,
                "grace": lambda: False,
                "stopped": lambda: any(r["phase"] == "fine_search" for r in rows()),
                "stalled": lambda: any(r["phase"] == "fine_search" for r in rows()),
                "undecided": lambda: any(r["phase"] == "fine_search" for r in rows()),
                "paused_owner": lambda: any(r["phase"] == "fine_search" for r in rows()),
                "quarantined": lambda: any(r["phase"] == "coarse_search" and r["core"] > 1 for r in rows()),
            }
            if to == "crash":
                if not self.act or self.act["kind"] != "test":
                    raise ApiError(409, "no test is running to crash")
                self.act["req"]["outcome"] = "crash"
                self.act["req"]["msg"] = "system reset during the test"
                self._finish("crash")
                return {"jumped": to}
            if to not in preds:
                raise ApiError(400, f"unknown jump target {to!r}; one of: boot, fetching_tools, no_network, idle, error, paused, foreign, crash, "
                                    + ", ".join(preds))
            reset()
            cfg = copy.deepcopy(self.config)
            if to == "complete_unvalidated":
                cfg["auto_validate"] = False
            if to == "complete_nobench":
                cfg["benchmark"] = False
            self.stretch_mode = {"complete_oneoff": "oneoff", "complete_nostretch": "none", "complete_owner_crashes": "none"}.get(to, "real")
            if to in ("preflight", "bench_stock", "paused"):  # these show the stock check itself: it has to run
                self.stock_check = None
            # the owner's session 1, from before round L and before the default margin became 3: it ran at 2
            cfg["hardening_tiers"] = copy.deepcopy(SESSION1_TIERS)
            cfg["bench_margin_steps"] = 2
            self.new_session(cfg)
            self.s["full_pass"] = False
            ff(preds[to])
            if to == "paused_owner":
                self.pause()
            elif to == "stopped":
                self.stop()
            elif to == "undecided":  # same board and model, other per-core ratings: the owner must answer
                self.undecided = True
                item = self._cancel_running("no verdict, the step will be run again")
                self._hold("pause", "The CPU's per-core ratings differ from when this session was saved: "
                                    "the CPU was replaced or a BIOS update changed them.", item)
            elif to == "stalled":  # the pump stops: the session pauses with that reason
                pump = self.fans.find("nct6799-pwm2")
                pump.update(_stuck=True, _rpm=0, _spun=True, _target=pump["_target"] or 72)
                self.fans.stall(pump)
            elif to == "complete_owner_crashes" and self.n == 8:
                # the owner's session 1 as the real tuner stored it: cores 1 and 2 each crashed once in a single-core test
                # (tests 42 and 53, at −41 and −35), charged to nobody (`blamed` and `per_core` null), among their failures
                tests = self.s["tests"]
                for t in tests:
                    if t["verdict"] == "crash":
                        t.update(verdict="fail", per_core={str(c): "fail" for c in t["cores"]}, blamed=None)
                for r in rows():
                    r["crash_count"] = 0
                for c, off in ((1, -41), (2, -35)):
                    t = next(t for t in tests if t["cores"] == [c] and t["verdict"] == "fail")
                    t.update(verdict="crash", co={str(c): off}, per_core=None, blamed=None, ended_at=None,
                             message="system reset during the test", coverage=None)
                    self.s["rows"][c]["crash_count"] = 1
            elif to == "grace":
                self.s["poweroff_when_done"] = True
                self.act["poweroff_at"] = time.time() + self.a.grace
                self.log("info", None, "Power-off: the session completed with power off when done")
            elif to == "quarantined":
                c = next(r["core"] for r in rows() if r["phase"] == "coarse_search")
                item = self._cancel_running("quarantined")
                self._hold("quarantine", "The PC crashed 3 times in a row right after resuming, so tuning is stopped "
                                         "until you look at it. All cores are back at stock (offset 0). The last offsets are unsafe on "
                                         "this machine: lower the offset limit in the settings, improve the cooling, or check the PBO "
                                         "settings in the BIOS, then resume.", item)
        self.state_now = None
        self.bump()
        return {"jumped": to}


SIM: Sim


class Server(ThreadingHTTPServer):
    daemon_threads = True
    # Windows SO_REUSEADDR lets a second server bind a busy port and steal connections;
    # bind exclusively there so a taken port fails loudly.
    allow_reuse_address = sys.platform != "win32"

    def server_bind(self):
        if sys.platform == "win32":
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        super().server_bind()


class Handler(BaseHTTPRequestHandler):
    server_version = "zencurved-mock/0.1"

    def log_message(self, fmt, *args):
        if SIM.a.verbose:
            super().log_message(fmt, *args)

    def end_headers(self):
        self.send_header("Content-Security-Policy", CSP)
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        super().end_headers()

    def send_json(self, code, obj, headers=None):
        if self._raw is None:  # refused before the body was read: drain it so the reply arrives intact
            self.rfile.read(min(int(self.headers.get("Content-Length") or 0), MAX_BODY))
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def raw_body(self):
        if self._raw is None:
            try:
                n = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                n = -1
            if n < 0:
                self._raw = b""
                raise ApiError(400, "bad Content-Length")
            if n > MAX_BODY:
                raise ApiError(413, "body over 64 KiB")
            self._raw = self.rfile.read(n) if n else b""
        return self._raw

    def body(self):
        raw = self.raw_body()
        if not raw.strip():
            return {}
        try:
            return json.loads(raw)
        except ValueError:
            raise ApiError(400, "body is not valid JSON")

    def signed(self, method):
        """docs/api.md "Signed requests", in its order. Returns (device, counter)."""
        m = AUTH_RE.fullmatch(self.headers.get("Authorization", ""))
        dev = SIM.devices.get(m[1]) if m else None
        counter, t = (int(m[2]), int(m[4])) if m else (0, 0)
        if dev and time.time() - dev["used"] > KEY_IDLE_DAYS * 86400:  # the key expired: gone like a revoked one
            del SIM.devices[dev["id"]]
            dev = None
        if not dev or counter > 2**53 - 1 or t > 2**53 - 1:
            raise ApiError(401, "this device is not paired", {"code": "unpaired"})
        forced = SIM.force_stale.pop(0) if SIM.force_stale else None
        if forced == "unpaired":  # what a revoked device, or another stick at this address, would hear
            raise ApiError(401, "this device is not paired", {"code": "unpaired"})
        if forced == "counter" or counter <= dev["counter"]:
            raise ApiError(401, "counter already used", {"code": "stale_counter", "last_counter": dev["counter"]})
        clock = SIM.clock()
        if forced == "time" or m[3] != clock["epoch"] or abs(t - clock["ms"]) > CLOCK_WINDOW_MS:
            raise ApiError(401, "request time is outside the daemon's clock window", {"code": "stale_time", "clock": clock})
        raw = self.raw_body()
        want = mac(dev["key"], f"zc1\n{method}\n{self.path}\n{counter}\n{m[3]}\n{t}\n{hashlib.sha256(raw).hexdigest()}").hex()
        if not hmac.compare_digest(want, m[5]):
            raise ApiError(401, "signature does not match", {"code": "bad_signature"})
        dev["counter"], dev["last_seen_at"], dev["used"] = counter, now_ms(), time.time()
        return dev, counter

    def host_ok(self):
        """docs/api.md "Host header": an IP literal, the hostname or <hostname>.local."""
        host = (self.headers.get("Host") or "").strip().lower()
        if host.startswith("["):
            return "]" in host
        name = host.rsplit(":", 1)[0] if host.count(":") == 1 else host
        return bool(re.fullmatch(r"\d{1,3}(\.\d{1,3}){3}", name)) or name in ("zencurve", "zencurve.local")

    def do_GET(self):
        self.route("GET")

    def do_PUT(self):
        self.route("PUT")

    def do_POST(self):
        self.route("POST")

    def do_PATCH(self):
        self.route("PATCH")

    def do_DELETE(self):
        self.route("DELETE")

    def route(self, method):
        self._raw = None if self.headers.get("Content-Length") else b""
        if SIM.is_down():
            self.close_connection = True  # a rebooting machine answers nothing
            return
        if not self.host_ok():
            body = b"zencurve: open this page by the address shown on the machine's own screen, not by this name.\n"
            self.send_response(421)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        url = urlsplit(self.path)
        path, q = url.path, parse_qs(url.query)
        try:
            if path == "/api/stream" and method == "GET":
                return self.stream()
            if method == "GET" and path in ("/dev/tty", "/dev/tty.html", "/dev/tty.js", "/dev/tty.css"):
                # the stand-in for the machine's own screen: the console code as QR and text
                return self.static("/dev/tty.html" if path == "/dev/tty" else path)
            if path == "/api/diagnostics" and method == "GET":
                return self.diagnostics()
            if path.startswith("/api/") or path.startswith("/dev/"):
                with SIM.cond:
                    result = self.api(method, path, q)
                    if method == "GET" and path not in ("/api/config", "/api/devices") and not path.startswith("/dev/"):
                        result = SIM.garble(result)
                code = 200
                if isinstance(result, tuple):
                    code, result = result
                return self.send_json(code, result)
            if method != "GET":
                raise ApiError(404, "not found")
            return self.static(path)
        except ApiError as e:
            self.send_json(e.code, e.body, e.headers)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass

    def api(self, method, path, q):
        def qint(name, default, lo, hi):
            raw = q.get(name, [None])[0]
            if raw is None:
                return default
            try:
                v = int(raw)
            except ValueError:
                raise ApiError(400, f"{name} must be an integer")
            if not lo <= v <= hi:
                raise ApiError(400, f"{name} must be {lo}-{hi}")
            return v

        if method == "GET":
            if path == "/api/status":
                return SIM.status()
            if path == "/api/system":
                return SIM.system()
            if path == "/api/config":
                return {"config": SIM.config, "defaults": DEFAULT_CONFIG}
            if path == "/api/events":
                if "tail" in q:
                    ev = SIM.events[-min(qint("tail", 200, 1, 10**9), 1000):]
                    return {"events": ev, "next_after": ev[-1]["id"] if ev else 0}
                after = qint("after", 0, 0, 2**62)
                limit = min(qint("limit", 200, 1, 10**9), 1000)
                ev = SIM.events_after(after, limit)
                return {"events": ev, "next_after": ev[-1]["id"] if ev else after}
            if path == "/api/devices":
                dev, _ = self.signed(method)
                return {"devices": [SIM.device_row(d, dev) for d in SIM.devices.values()], "max": MAX_DEVICES}
            if path == "/api/fans":
                return SIM.fans.body()
            if path == "/api/telemetry":
                to = qint("to", now_ms(), 0, 2**53)
                frm = qint("from", to - 600_000, 0, 2**53)
                if frm > to:
                    raise ApiError(400, "from must not be after to")
                if SIM.telemetry_busy > 0:
                    SIM.telemetry_busy -= 1
                    raise ApiError(503, "The telemetry history is answering another request.", headers={"Retry-After": "1"})
                return SIM.telemetry_range(frm, to, min(qint("points", 600, 1, 2**31), 2000))
            if path == "/dev/console":
                host = self.headers.get("Host") or f"127.0.0.1:{SIM.a.port}"
                return {"code": SIM.console_code, "url": f"http://{host}/#pair={SIM.console_code}"}
            if path == "/api/results":  # without ?margin=: the margin the session's benchmark ran at
                return self.results(qint("margin", None, 0, 10), qint("session", None, 0, 2**53))
            if path == "/api/machines":
                return SIM.machine_rows()
            if path == "/api/checks":
                return SIM.check_rows(qint("limit", 20, 1, 100))
            if path == "/api/sessions":
                keys = ("id", "machine", "created_at", "updated_at", "status", "status_reason", "cpu_model", "bios_version", "cores_done", "cores_total",
                        "validated_from")
                machine = qint("machine", None, 0, 2**31)
                for s in SIM.sessions:
                    if s is SIM.s and s["status"] != "stopped":
                        s["cores_done"] = sum(r["phase"] == "hardened" for r in s["rows"])
                return {"sessions": [{k: s.get(k) for k in keys} for s in reversed(SIM.sessions)
                                     if machine is None or s.get("machine") == machine]}
            if path.startswith("/api/sessions/"):
                sid = path.rsplit("/", 1)[1]
                core = qint("core", None, 0, 4096)
                limit = qint("limit", 200, 0, 1 << 31)  # the newest `limit` tests; 0: every test of the session
                for s in SIM.sessions:
                    if str(s["id"]) == sid:
                        keys = ("id", "machine", "created_at", "updated_at", "status", "status_reason", "cpu_model", "bios_version", "cores_done", "cores_total",
                                "validated_from")
                        tests = s["tests"] if core is None else [t for t in s["tests"] if core in t["cores"]]
                        return {**{k: s.get(k) for k in keys}, "cores": SIM.core_rows(s),
                                "bench": copy.deepcopy(s.get("bench")), "tests": list(reversed(tests[-limit:] if limit else tests))}
                raise ApiError(404, f"session {sid} not found")
        if method == "POST" and path == "/api/machine":
            self.signed(method)
            if SIM.chk:
                raise ApiError(409, RUN_BUSY)
            return SIM.answer_machine(self.body())
        if method == "DELETE" and path == "/api/machine/stock-check":  # the next session runs the stock check again
            self.signed(method)
            s = SIM.s
            if s and s["status"] in ("running", "paused") and "preflight" in ((s.get("phase") or {}).get("kind"), (s.get("saved_phase") or {}).get("kind") if s["status"] == "paused" else None):
                raise ApiError(409, "The stock check is running in this session; it can be asked for again once it has passed or the session has ended.")
            if SIM.stock_check is not None:
                SIM.stock_check = None
                SIM.log("info", None, "The stock check of this machine was forgotten from a paired device: the next session runs it again.")
            SIM.bump()
            return {}
        if method == "PATCH" and path.startswith("/api/machines/"):
            self.signed(method)
            m = next((x for x in SIM.machines if str(x["id"]) == path.rsplit("/", 1)[1]), None)
            if not m:
                raise ApiError(404, "no such machine")
            body = self.body()
            name = body.get("name") if isinstance(body, dict) else 0
            if name is not None and not name_ok(name):
                raise ApiError(400, "name must be 1-40 characters, trimmed, without control or format characters, or null")
            m["name"] = name
            return next(x for x in SIM.machine_rows()["machines"] if x["id"] == m["id"])
        if method == "POST" and path == "/api/pair":
            if (self.headers.get("Content-Type") or "").split(";")[0].strip().lower() != "application/json":
                raise ApiError(415, "Content-Type must be application/json")
            origin = self.headers.get("Origin")
            if origin and urlsplit(origin).netloc != self.headers.get("Host"):
                raise ApiError(403, "Origin does not name this host")
            return SIM.pair(self.body(), self.client_address[0])
        if path.startswith("/api/fans") and method in ("PUT", "POST"):
            self.signed(method)
            if method == "PUT" and path == "/api/fans":
                return SIM.fans.put(self.body())
            if method == "POST" and path == "/api/fans/access":
                return SIM.fans.access(self.body())
            m = re.fullmatch(r"/api/fans/([^/]+)/identify", path)
            if method == "POST" and m:
                return 202, SIM.fans.identify(m[1])
            raise ApiError(404, "not found")
        if path.startswith("/api/devices"):
            dev, counter = self.signed(method)
            if method == "POST" and path == "/api/devices/pairing":
                return SIM.register_code(dev, counter, self.body())
            target = SIM.devices.get(path.rsplit("/", 1)[1]) if path.count("/") == 3 else None
            if not target or method not in ("PATCH", "DELETE"):
                raise ApiError(404, "no such device")
            if method == "DELETE":
                SIM.revoke(target, dev)
                return {}
            body = self.body()
            name = body.get("name") if isinstance(body, dict) else None
            if not name_ok(name):
                raise ApiError(400, "name must be 1-40 characters, trimmed, without control or format characters")
            target["name"] = name
            SIM.bump()
            return SIM.device_row(target, dev)
        if method == "PUT" and path == "/api/config":
            self.signed(method)
            try:
                cfg, warnings = read_config(self.body())
            except ValueError as e:
                raise ApiError(400, "invalid config", {"errors": [str(e)]})
            errors = validate(cfg)
            if errors:
                raise ApiError(400, "invalid config", {"errors": errors})
            SIM.config = cfg
            SIM.log("info", None, "Tuner config updated; it applies to the next session")
            return {"config": cfg, "warnings": warnings}
        if path == "/api/check" and method in ("POST", "DELETE"):
            self.signed(method)
            return SIM.check_start(self.body(), WHO) if method == "POST" else SIM.check_stop(WHO)
        if method == "POST" and path == "/api/curve-shaper/check":
            self.signed(method)
            return SIM.shaper_start(WHO)
        if method == "POST" and path == "/api/power":
            self.signed(method)
            return 202, SIM.power(self.body(), WHO)
        if method == "POST" and path.startswith("/api/session/"):
            self.signed(method)
            if SIM.chk:
                raise ApiError(409, RUN_BUSY)
            action = path.rsplit("/", 1)[1]
            body = self.body()
            if path.startswith("/api/session/cores/"):
                if not action.isdigit():
                    raise ApiError(404, "unknown core")
                return SIM.core_action(int(action), body, WHO)
            if action == "start":
                return SIM.start(body)
            if action == "options":
                return SIM.options(body, WHO)
            if action in ("pause", "resume", "stop"):
                return getattr(SIM, action)(WHO)
            if action == "check-performance":
                return SIM.check_performance(WHO)
            if action == "validate-again":
                return SIM.validate_again(WHO)
        if path == "/dev/jump" and method in ("GET", "POST"):
            return SIM.jump(q.get("to", [""])[0])
        if path == "/dev/devices" and method == "POST":  # fake devices for a populated list
            t = now_ms()
            for name, seen in (("Pixel 8", t - 42_000), ("Workshop laptop · Firefox", t - 26 * 3600_000), ("iPad", None)):
                if len(SIM.devices) < MAX_DEVICES:
                    did = secrets.token_hex(8)
                    SIM.devices[did] = {"id": did, "name": name, "created_at": t - 9 * 86400_000, "last_seen_at": seen,
                                        "key": secrets.token_bytes(32), "counter": 0, "used": time.time()}
            return {"devices": len(SIM.devices)}
        if path == "/dev/stale" and method == "POST":  # ?seq=counter,time,unpaired: the next signed requests get these 401s in order
            seq = [x for x in q.get("seq", [""])[0].split(",") if x]
            if any(x not in ("counter", "time", "unpaired") for x in seq):
                raise ApiError(400, "seq is a comma separated list of counter, time and unpaired")
            SIM.force_stale = seq
            return {"seq": seq}
        if path == "/dev/expire" and method == "POST":  # every add-device code expires now; ?keys=1: every device key too
            for c in SIM.codes.values():
                if not c["console"]:
                    c["expires"] = 0
            if q.get("keys"):
                for d in SIM.devices.values():
                    d["used"] = 0
            return {}
        if path == "/dev/fan" and method == "POST":  # ?id=<header>&stuck=1|0 (rotor), &now=1 (stall at once); ?blind=<sensor ids>
            h = SIM.fans.find(q.get("id", [""])[0])
            if "id" in q and not h:  # a wrong id must not look like success
                raise ApiError(404, f"no fan header {q['id'][0]}", {"headers": [x["id"] for x in SIM.fans.headers]})
            if "stuck" in q and h:
                h["_stuck"] = q["stuck"][0] == "1"
                if h["_stuck"] and q.get("now"):
                    h["_rpm"], h["_zero"] = 0, time.time() - 10
                    if h["_target"] is None:
                        h["_target"] = h["fixed_pct"] or 100
                    SIM.fans.stall(h)
            if "reject" in q and h:  # e.g. reject=curve.points.1,curve.sources.0: what a refused PUT looks like at one entry
                h["_reject"] = [f for f in q["reject"][0].split(",") if f]
            if "fallback" in q and h:  # a controllable header with a notice: its BIOS mode was lost, it runs at full speed when not driven
                h["reason"] = ("The saved BIOS mode of this header was unreadable: it cannot be given back to the BIOS in this boot "
                               "and runs at full speed whenever zencurve does not drive it.") if q["fallback"][0] == "1" else None
            if "blind" in q:
                SIM.fans.blind = set(filter(None, q["blind"][0].split(",")))
                if q.get("now"):
                    for x in SIM.fans.headers:
                        if x["mode"] == "curve" and all(s in SIM.fans.blind for s in x["curve"]["sources"]):
                            x["_blind"] = time.time() - 10
            SIM.bump()
            return SIM.fans.body()
        if path == "/dev/ui-build" and method == "POST":  # the stick got a new image: another `ui_build` (?set=<16 hex>, else a random one)
            SIM.ui_build = None if q.get("clear") else q.get("set", [secrets.token_hex(8)])[0]
            SIM.bump()
            return {"ui_build": SIM.ui_build}
        if path == "/dev/telemetry-busy" and method == "POST":  # ?n=N: the next N GET /api/telemetry answer 503 (default 1)
            SIM.telemetry_busy = int(q.get("n", ["1"])[0])
            return {"busy": SIM.telemetry_busy}
        if path == "/dev/diag" and method == "POST":  # ?next=500|503: what the next GET /api/diagnostics answers
            SIM.diag_next = q.get("next", [None])[0]
            return {"next": SIM.diag_next}
        if path == "/dev/streams" and method == "POST":  # ?max=N event streams (0 refuses every new one)
            SIM.max_streams = int(q.get("max", ["32"])[0])
            return {"max": SIM.max_streams, "open": SIM.streams}
        raise ApiError(404, "not found")

    def diagnostics(self):
        """GET /api/diagnostics (signed): text/plain after a while; 503 while another run is in progress."""
        with SIM.cond:
            self.signed("GET")
            forced, SIM.diag_next = SIM.diag_next, None
            if SIM.diag_running or forced == "503":
                raise ApiError(503, "a diagnostics run is already in progress", headers={"Retry-After": "5"})
            if forced == "500":
                raise ApiError(500, "the diagnostics did not finish in time")
            SIM.diag_running = True
        try:
            time.sleep(SIM.a.diag_seconds)
            with SIM.cond:
                body = SIM.diagnostics().encode()
        finally:
            SIM.diag_running = False
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def results(self, margin, sid=None):
        s = SIM.s if sid is None else next((x for x in SIM.sessions if x["id"] == sid), None)
        if not s:
            raise ApiError(404, "no session")
        if margin is None:
            margin = min(10, (s.get("bench") or {}).get("margin", 2))
        complete = s["status"] == "completed" and not any(r["provisional"] for r in s["rows"] if r["core"] in s["order"])
        # capped by this machine's test runs, and not final where a later one failed a value: at this response's margin
        sheet = SIM.sheet_rows(s, margin)
        rows, lines = [], []
        for r in s["rows"]:
            if r["core"] not in s["order"]:
                continue
            x = sheet[r["core"]]
            rec = x["recommended_bios"]
            perf = (s.get("perf") or {}).get(r["core"])
            rows.append({"core": r["core"], "phase": r["phase"], "validated": x["validated"], "provisional": r["provisional"],
                         "recommended_bios": rec,
                         "perf": None if not perf else {k: v for k, v in perf.items() if not k.startswith("_")},
                         "note": x["note"], "contradicted": x["contradicted"]})
            shown = "(excluded)" if r["phase"] == "excluded" else "(not finished)" if rec is None else \
                f"{signed(rec)}{' (not final: a later test failed it)' if x['contradicted'] else ' (provisional)' if r['provisional'] else ''}"
            line = f"Core {r['core']}: {shown}"
            lines.append(f"{line} – {x['note']}" if x["note"] else line)
        return {"session_id": s["id"], "machine": s.get("machine"), "complete": complete, "margin": margin, "cores": rows,
                "contradicted_cores": [r["core"] for r in rows if r["contradicted"]], "text": "\n".join(lines)}

    def stream(self):
        raw = self.headers.get("Last-Event-ID")
        try:
            last = int(raw) if raw is not None else None
        except ValueError:
            last = None
        with SIM.cond:
            refused = SIM.streams >= SIM.max_streams
            if not refused:
                SIM.streams += 1
        if refused:  # docs/api.md "Connection limits"
            return self.send_json(503, {"error": "too many event streams"}, {"Retry-After": "5"})
        try:
            self.stream_body(last)
        finally:
            with SIM.cond:
                SIM.streams -= 1

    def stream_body(self, last):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        with SIM.cond:
            if last is None:
                last = SIM.next_event - 1
        first = True
        try:
            self.wfile.write(b"retry: 2000\n\n")
            while True:
                with SIM.cond:
                    if not first:
                        SIM.cond.wait(timeout=1.0)
                    first = False
                    if SIM.is_down():
                        return
                    logs = SIM.events_after(last)
                    status = SIM.garble(SIM.status())
                out = []
                for e in logs:
                    out.append(f"id: {e['id']}\nevent: log\ndata: {json.dumps(SIM.garble(e))}\n\n")
                    last = e["id"]
                out.append(f"event: status\ndata: {json.dumps(status)}\n\n")
                self.wfile.write("".join(out).encode())
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
            return

    def static(self, path):
        rel = "index.html" if path in ("", "/") else path.lstrip("/")
        f = (WEB / rel).resolve()
        if WEB not in f.parents or not f.is_file():
            raise ApiError(404, "not found")
        data = f.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", TYPES.get(f.suffix, "application/octet-stream"))
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        self.wfile.write(data)


def main():
    global SIM
    p = argparse.ArgumentParser(description="zencurve dev mock server (serves web/ + fake API)")
    p.add_argument("--host", default="127.0.0.1", help="bind address (0.0.0.0 to test from a phone)")
    p.add_argument("--port", type=int, default=8090)
    p.add_argument("--cores", type=int, default=8, help="simulated core count (6-96)")
    p.add_argument("--speed", type=float, default=20.0, help="simulated seconds per real second")
    p.add_argument("--seed", type=int, default=7)
    p.add_argument("--downtime", type=float, default=6.0, help="seconds the API is dark after a simulated crash")
    p.add_argument("--preflight-fail", action="store_true", help="the first preflight fails (pauses: fix RAM/EXPO first)")
    p.add_argument("--null-sensors", action="store_true", help="report package power and Vcore as null")
    p.add_argument("--supervisor", action="store_true", help="report an ESP32 supervisor")
    p.add_argument("--simulate-flag", action="store_true", help="report daemon.simulate = true")
    p.add_argument("--chaos", type=float, default=0.0, metavar="P",
                   help="replace each status/log field with null or a wrong type with probability P (robustness testing)")
    p.add_argument("--pair-code", default=None, metavar="CODE",
                   help="first console pairing code (default: random); replaced by a random one once used")
    p.add_argument("--grace", type=float, default=60.0, help="seconds of the power-off-when-finished grace period")
    p.add_argument("--fans-access", action="store_true",
                   help="the firmware reserves the fan controller: /api/fans is unavailable until access is allowed and the mock rebooted")
    p.add_argument("--efi-readonly", action="store_true", help="POST /api/fans/access answers 412")
    p.add_argument("--supervisor-lost", action="store_true", help="report supervisor.lost = true")
    p.add_argument("--no-firmware-setup", action="store_true", help="report firmware_setup = false (no restart into BIOS)")
    p.add_argument("--no-core-rating", action="store_true", help="report every core's rating and rank as null")
    p.add_argument("--curve-shaper", choices=["works", "no_effect", "unclear", "unmeasurable", "refused", "unsupported"], default="works",
                   help="what the simulated CPU does with the Curve Shaper (its check's verdict; refused: the SMU refuses every write), "
                        "or that it has none")
    p.add_argument("--exchange", choices=["present", "missing", "error"], default="present",
                   help="the ZENCURVE drive: present (written at start), missing, or its last use failed")
    p.add_argument("--positive-core", type=int, default=None, metavar="N",
                   help="core N is unstable at 0 and needs +4: the search gives it more voltage than stock")
    p.add_argument("--no-stock-check", action="store_true", help="this machine has no stock check on record: the first session runs it")
    p.add_argument("--limits", type=lambda v: [int(x) for x in v.split(",")], default=None, metavar="L0,L1,...",
                   help="each core's stability limit for the sessions (one per core), instead of the owner's 7700X evidence")
    p.add_argument("--diag-seconds", type=float, default=2.5, help="how long GET /api/diagnostics takes")
    p.add_argument("--no-telemetry-file", action="store_true",
                   help="GET /api/telemetry answers persistent: false and only the last 60 min, as without telemetry.db")
    p.add_argument("--undecided", action="store_true",
                   help="start with machine.undecided: same board and CPU model, other per-core ratings")
    p.add_argument("--verbose", action="store_true", help="log every request")
    a = p.parse_args()
    if a.limits is not None and len(a.limits) != a.cores:
        p.error(f"--limits needs one value per core ({a.cores})")
    if not 1 <= a.cores <= 256:
        p.error("--cores must be 1-256")
    if a.port == 8080:
        p.error("port 8080 is reserved; use another port")
    if a.pair_code is not None:
        a.pair_code = normalize_code(a.pair_code)
        if not a.pair_code:
            p.error("--pair-code must be 16 characters of A-Z and 2-7")
    SIM = Sim(a)

    def ticker():
        while True:
            time.sleep(0.2)
            with SIM.cond:
                SIM.tick()

    threading.Thread(target=ticker, daemon=True).start()
    srv = Server((a.host, a.port), Handler)
    print(f"zencurve mock: http://{a.host}:{a.port}/  ({a.cores} cores, speed x{a.speed:g})", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
