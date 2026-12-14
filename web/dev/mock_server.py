#!/usr/bin/env python3
"""Dev-only mock of zencurved (not shipped).

Serves web/ and implements every endpoint of docs/api.md against a simulated session that
progresses over time: tool download (one checksum failure + retry), preflight at stock
offsets, coarse/fine search with a thermal stop, a system crash (the API goes dark like a
reboot), a failed confirm with back-off, hardening tiers including a frequency-capped
"curve" tier, validation stages 1-7 with a failing stage and a crash hunt, completion.
Python 3 standard library only. Control token: dev. See README.md.
"""
from __future__ import annotations

import argparse
import copy
import json
import random
import socket
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

TOKEN = "dev"
WEB = Path(__file__).resolve().parent.parent
TYPES = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".json": "application/json",
    ".txt": "text/plain; charset=utf-8",
}


def now_ms() -> int:
    return int(time.time() * 1000)


def tier(backend, mode, fft, profile):
    return {"backend": backend, "stress_mode": mode, "fft_preset": fft, "profile": profile}


# zc-tuner TunerConfig::default(), plus a "curve" hardening tier (frequency-capped tests).
DEFAULT_CONFIG = {
    "start_offset": 0, "coarse_step": 5, "fine_step": 1, "direction": -1,
    "search_duration_seconds": 60, "confirm_duration_seconds": 300,
    "validate_duration_seconds": 300, "max_offset": -50, "max_confirm_retries": 2,
    "cores_to_test": None, "test_order": "sequential", "backend": "mprime",
    "stress_mode": "sse", "fft_preset": "small", "stretch_threshold_pct": 3.0,
    "midpoint_jump_threshold": 3, "abort_on_consecutive_failures": 0,
    "apparatus_failure_streak": 12, "resume_crash_quarantine_threshold": 3,
    "hunt_slot_seconds": 60, "max_unattributed_crash_hunts": 2,
    "allow_missing_thermal_sensor": False, "max_temperature_c": 95.0,
    "over_temp_grace_seconds": 3.0, "over_temp_hard_margin_c": 8.0,
    "max_thermal_retries": 3, "thermal_cooldown_seconds": 5.0, "max_apparatus_retries": 3,
    "inherit_current": False, "auto_validate": True, "backoff_preconfirm_multiplier": 2.0,
    "hardening_tiers": [
        tier("mprime", "avx2", "small", "sustained"),
        tier("mprime", "sse", "large", "sustained"),
        tier("mprime", "sse", "small", "spectrum"),
        tier("mprime", "sse", "small", "curve"),
    ],
    "max_core_time_seconds": 7200, "crash_penalty_steps": 3, "validate_transitions": True,
    "validate_spectrum": True, "spectrum_slot_seconds": 60, "validate_memory": True,
    "validate_soak": True, "soak_duration_seconds": 1800,
}
ENUMS = {
    "test_order": ["sequential", "round_robin", "weakest_first", "ccd_alternating", "ccd_round_robin"],
    "backend": ["mprime", "y_cruncher", "stressapptest"],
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


def spec_label(spec):
    return f"{SPEC_NAMES.get(spec['backend'], spec['backend'])} {spec['mode'].upper()} {spec['fft']}"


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
            warnings.append(f"unknown field {key} ignored")
        elif not type_ok(key, value, DEFAULT_CONFIG[key]):
            warnings.append(f"field {key} has the wrong type; default kept")
        else:
            cfg[key] = value
    for t in cfg["hardening_tiers"]:
        t.setdefault("profile", "sustained")
    return cfg, warnings


def validate(c):
    """Port of TunerConfig::validate()."""
    e = []
    if c["direction"] not in (-1, 1):
        e.append(f"direction must be -1 or 1, got {c['direction']}")
    if c["coarse_step"] < 1:
        e.append(f"coarse_step must be >= 1, got {c['coarse_step']}")
    if c["fine_step"] < 1:
        e.append(f"fine_step must be >= 1, got {c['fine_step']}")
    if c["fine_step"] > c["coarse_step"]:
        e.append(f"fine_step ({c['fine_step']}) must be <= coarse_step ({c['coarse_step']})")
    if c["cores_to_test"] is not None and not c["cores_to_test"]:
        e.append("cores_to_test is empty — no cores to test")
    for k in ("search_duration_seconds", "confirm_duration_seconds", "validate_duration_seconds", "midpoint_jump_threshold"):
        if c[k] < 1:
            e.append(f"{k} must be >= 1")
    for k, lo, hi in (("crash_penalty_steps", 1, 10), ("resume_crash_quarantine_threshold", 1, 20),
                      ("hunt_slot_seconds", 30, 600), ("spectrum_slot_seconds", 30, 600),
                      ("soak_duration_seconds", 60, 14400), ("max_unattributed_crash_hunts", 1, 10),
                      ("max_core_time_seconds", 1800, 14400)):
        if not lo <= c[k] <= hi:
            e.append(f"{k} must be {lo}-{hi}")
    if c["apparatus_failure_streak"] > 100:
        e.append("apparatus_failure_streak must be 0-100 (0 disables)")
    if 0 < c["apparatus_failure_streak"] <= c["max_confirm_retries"]:
        e.append("apparatus_failure_streak must exceed max_confirm_retries (legitimate confirm retries would trip it)")
    if not 60 <= c["max_temperature_c"] <= 110:
        e.append(f"max_temperature_c must be 60-110, got {c['max_temperature_c']}")
    for k in ("over_temp_grace_seconds", "over_temp_hard_margin_c", "thermal_cooldown_seconds", "stretch_threshold_pct"):
        if c[k] < 0:
            e.append(f"{k} must be >= 0")
    if c["backoff_preconfirm_multiplier"] <= 0:
        e.append("backoff_preconfirm_multiplier must be > 0")
    if abs(c["start_offset"]) > 100 or abs(c["max_offset"]) > 100:
        e.append("start_offset and max_offset must lie within the sane CO range")
    return e


class ApiError(Exception):
    def __init__(self, code, message, extra=None):
        super().__init__(message)
        self.code, self.body = code, {"error": message, **(extra or {})}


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
        self.mhz = [3000.0] * self.n
        self.tel = {"at": now_ms(), "tctl_c": 42.0, "package_w": 32.0, "vcore_v": 0.95, "core_mhz": {}}
        self.last_tel = 0.0
        self.down_until = 0.0
        self.s = None
        self.act = None
        self.ff = False
        self.preflight_fail = a.preflight_fail
        self._seed_history()
        self.boot(fresh=True)

    # ----------------------------------------------------------------- plumbing
    def bump(self):
        with self.cond:  # RLock: re-entrant from callers that already hold it
            self.gen += 1
            self.cond.notify_all()

    def log(self, level, core, message):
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
        t = now_ms()
        model = CPU_MODELS.get(self.n, f"AMD Ryzen {self.n}-Core Processor")
        for status, reason, done, age in (("stopped", "Stopped by the owner", 3, 5), ("completed", None, self.n, 2)):
            sid = self.next_session
            self.next_session += 1
            self.sessions.append({"id": sid, "created_at": t - age * 86400000, "updated_at": t - age * 86400000 + 5 * 3600000,
                                  "status": status, "status_reason": reason, "cpu_model": model, "bios_version": "3854",
                                  "cores_done": done, "cores_total": self.n, "cores": [], "tests": []})

    def boot(self, fresh=False):
        t = time.time()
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
                    "duration_s": round(a["duration"], 1), "elapsed_s": round(min(t - a["started"], a["duration"]), 1)}
        if s and a and a["kind"] == "wait":
            wait = {"reason": a["reason"], "until_at": int(a["end"] * 1000)}
        sup = {"present": False, "armed": False, "last": None}
        if self.a.supervisor:
            sup = {"present": True, "armed": bool(s and st in ("running", "waiting")),
                   "last": {"at": now_ms() - 3 * 3600000, "cause": "heartbeat lost for 60 s", "outcome": "cold power cycle, host said HELLO after 41 s"}}
        return {
            "daemon": {"state": st, "reason": reason, "since_at": self.since_at, "version": "0.1.0", "simulate": self.a.simulate_flag},
            "session": None if not s else {"id": s["id"], "created_at": s["created_at"], "phase": s["phase"],
                                           "reason": s["reason"], "validation_dirty": s["validation_dirty"]},
            "test": test,
            "wait": wait,
            "cores": [] if not s else [dict(r) for r in s["rows"]],
            "telemetry": self.tel,
            "tools": [{k: v for k, v in tl.items() if not k.startswith("_")} for tl in self.tools],
            "supervisor": sup,
            "watchdog": {"device": "sp5100-tco", "timeout_s": 20},
        }

    def system(self):
        per_ccd = 6 if self.n in (6, 12) else 8
        return {
            "cpu": {"model": CPU_MODELS.get(self.n), "generation": "zen4",
                    "cores": [{"core": c, "cpus": [c, c + self.n], "ccd": c // per_ccd, "ccx": c // per_ccd,
                               "max_mhz": self.max_mhz[c]} for c in range(self.n)],
                    "x3d_ccds": []},
            "smu": {"version": "84.79.204", "co_range": [-50, 30]},
            "bios": {"vendor": "American Megatrends Inc.", "version": "3854", "date": "04/03/2026",
                     "board": "ROG STRIX X670E-E GAMING WIFI"},
            "kernel": "6.17.0-zencurve",
            "boot_id": self.boot_id,
            "network": {"hostname": "zencurve", "addresses": ["192.168.1.50", "fe80::1c2b:3ff:fe4d:5e6f"]},
        }

    # ----------------------------------------------------------------- time
    def tick(self):
        t = time.time()
        if t < self.down_until:
            return
        a = self.act
        if a and a["kind"] == "down":
            self.boot()
            self.verify_tools()
            self.act = {"kind": "recover", "end": t + 2.0}
            r = a["req"]
            core = r["stressed"][0] if len(r["stressed"]) == 1 else None
            self.log("warn", None, f"Pending test {a['id']} found at startup: the previous boot never finished it")
            self.log("error", core, f"Crash attributed to core {core} via kernel MCE (bank 1, previous boot): "
                                    f"{r['label']} — counted as a failure, crash penalty applied")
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
        if self.tools_ok() or t < self.boot_until or t < self.retry_at:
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
            self.act = {"kind": "test", "req": req, "id": self.next_test, "started": t, "started_at": now_ms(),
                        "duration": dur, "end": t + dur * frac}
            self.next_test += 1
            for c in req["stressed"]:
                s["rows"][c]["in_test"] = True
        elif kind == "wait":
            # at least 8 s so the UI countdown is visible even at high --speed
            self.act = {"kind": "wait", "reason": item[2], "end": t + max(8.0, self.real(item[1])), "item": item}
            self.log("info", None, f"Waiting: {item[2]}")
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
        self.log("warn" if kind == "pause" else "error", None,
                 f"Session {'paused' if kind == 'pause' else 'quarantined'}: {reason}")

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
        self.s["tests"].append({"id": a["id"], "label": r["label"], "verdict": verdict, "cores": r["stressed"],
                                "co": r["co"], "started_at": a["started_at"], "ended_at": now_ms(), "message": message})
        self.s["updated_at"] = now_ms()

    def _finish(self, outcome):
        a = self.act
        r = a["req"]
        verdict = {"pass": "pass", "fail": "fail", "crash": "fail", "thermal": "thermal"}[outcome]
        self._record(a, verdict, r.get("msg") if outcome != "pass" else None)
        if outcome == "crash" and not self.ff:
            for row in self.s["rows"]:
                row["in_test"] = False
            self.act = {"kind": "down", "req": r, "id": a["id"]}
            self.down_until = time.time() + self.a.downtime
            self.bump()  # wakes SSE handlers so they drop their connections
            return
        if outcome == "crash":
            self.log("error", r["stressed"][0], f"Crash attributed to core {r['stressed'][0]} via kernel MCE: {r['label']}")
        self._advance(outcome)

    def _complete(self):
        s = self.s
        unvalidated = s.get("unvalidated")  # finished without validation: values stay provisional
        s["phase"] = {"kind": "complete"}
        s["status"], s["status_reason"] = "completed", unvalidated
        s["reason"] = unvalidated
        for r in s["rows"]:
            r.update(provisional=bool(unvalidated), in_test=False,
                     current=r["best"] if r["best"] is not None else r["baseline"])
        self.act = {"kind": "complete"}
        if unvalidated:
            self.log("warn", None, f"Session {s['id']} finished, but the values are NOT validated: {unvalidated}")
        else:
            self.log("info", None, f"Session {s['id']} complete: every core validated; results are final")
        self.bump()

    # ----------------------------------------------------------------- the tuner script
    def T(self, label, workload, stressed, co, nominal, outcome="pass", cap=None, msg=None):
        return ("test", {"label": label, "workload": workload, "stressed": list(stressed),
                         "co": {str(k): v for k, v in co.items()}, "freq_cap_mhz": cap,
                         "nominal": nominal, "outcome": outcome, "msg": msg})

    def outcome(self, c, off, stage):
        """Hidden truth: each core is stable down to its limit; a few scripted surprises."""
        s = self.s
        unstable = (off - self.limits[c]) * s["cfg"]["direction"] > 0
        if stage == "coarse_search" and not s["thermal_done"] and c == s["order"][0] and off == s["cfg"]["start_offset"] + 2 * s["cfg"]["direction"] * s["cfg"]["coarse_step"]:
            s["thermal_done"] = True
            return "thermal"
        if stage == "confirming" and not s["confirm_fail_done"] and c == s["order"][min(2, self.n - 1)]:
            s["confirm_fail_done"] = True
            return "fail"
        if stage == "curve" and c in s["curve_weak"] and (off - self.limits[c] + s["cfg"]["direction"]) * s["cfg"]["direction"] > 0:
            return "fail"  # low on the V/f curve this core tolerates one step less
        if unstable and not s["crash_done"] and c == s["order"][min(1, self.n - 1)]:
            s["crash_done"] = True
            return "crash"
        return "fail" if unstable else "pass"

    def run_core(self, c, off, phase, nominal, spec, spectrum=False, cap=None, stage=None):
        s, row = self.s, self.s["rows"][c]
        row["phase"], row["current"] = phase, off
        while True:
            out = self.outcome(c, off, stage or phase)
            msg = {"fail": "mprime: FATAL ERROR: Rounding was 0.5, expected less than 0.4",
                   "thermal": f"Tctl 96.4 °C above {s['cfg']['max_temperature_c']} °C for 3 s",
                   "crash": "system reset during the test"}.get(out)
            extra = (", spectrum" if spectrum else "") + (f", curve point {cap} MHz" if cap else "")
            self.log("info", c, f"Testing core {c} at offset {off} (phase: {phase})")
            res = yield self.T(f"core {c} {phase} at {off} ({spec_label(spec)}{extra})",
                               {"kind": "single", "spec": spec, "spectrum": spectrum}, [c],
                               {c: off}, nominal, out, cap, msg)
            if res == "thermal":
                row["thermal_aborts"] += 1
                self.log("warn", c, f"Thermal stop on core {c} at {off}: {msg}; retrying the same offset after a cooldown")
                yield ("wait", max(30.0, s["cfg"]["thermal_cooldown_seconds"] * 8), f"thermal cooldown after Tctl 96.4 °C on core {c}")
                continue
            if res == "crash":
                row["crash_count"] += 1
            elif res == "fail":
                self.log("warn", c, f"Core {c} failed at {off}: {msg}")
            else:
                self.log("info", c, f"Core {c} passed at {off}")
            return res

    def tune_core(self, c):
        s = self.s
        cfg, row = s["cfg"], s["rows"][c]
        d, base = cfg["direction"], s["base_spec"]
        off, fail_at = cfg["start_offset"], None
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
                self.log("warn", c, f"Crash penalty: core {c} search bound moved to {fail_at}")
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
        self.log("info", c, f"Core {c} settled at {off}")
        res = yield from self.run_core(c, off, "confirming", cfg["confirm_duration_seconds"], base)
        while res != "pass":
            row["phase"] = "failed_confirm"
            off -= d * cfg["fine_step"]
            self.log("warn", c, f"Core {c} failed its confirm run; backing off to {off}")
            nominal = cfg["search_duration_seconds"] * cfg["backoff_preconfirm_multiplier"]
            res = yield from self.run_core(c, off, "backoff_preconfirm", nominal, base)
            if res == "pass":
                res = yield from self.run_core(c, off, "backoff_confirming", cfg["confirm_duration_seconds"], base)
            row["best"] = off
            s["validation_dirty"] = s["validated_once"]
        row["phase"] = "confirmed"
        self.log("info", c, f"Core {c} confirmed at {off}")
        i = 0
        tiers = cfg["hardening_tiers"]
        while i < len(tiers):
            t = tiers[i]
            row["hardening_tier"] = i
            spec = {"backend": t["backend"], "mode": t["stress_mode"], "fft": t["fft_preset"]}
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
            self.log("warn", c, f"Core {c} failed hardening tier {i + 1}; backing off to {off} and repeating the tier")
        row.update(phase="hardened", hardening_tier=None, current=off)
        self.log("info", c, f"Core {c} hardened at {off}")

    def validation(self):
        s = self.s
        cfg, rows, order = s["cfg"], s["rows"], s["order"]
        base = s["base_spec"]
        stages = [1, 2, 3] + [n for n, k in ((4, "validate_transitions"), (5, "validate_spectrum"),
                                             (6, "validate_memory"), (7, "validate_soak")) if cfg[k]]
        vd = cfg["validate_duration_seconds"]
        attempt = 0
        while True:
            attempt += 1
            clean = True
            for stage in stages:
                s["phase"] = {"kind": "validating", "stage": stage, "of": len(stages)}
                live = {c: rows[c]["best"] for c in order}
                for c in order:
                    rows[c]["current"] = rows[c]["best"]
                self.log("info", None, f"Validation stage {stage} of {len(stages)} started")
                if stage in (1, 5):
                    spectrum = stage == 5
                    for c in order:
                        nominal = cfg["spectrum_slot_seconds"] + 15 if spectrum else vd
                        yield self.T(f"validation stage {stage} slot: core {c} at {live[c]}, all offsets live ({spec_label(base)}{', spectrum' if spectrum else ''})",
                                     {"kind": "single", "spec": base, "spectrum": spectrum}, [c], live, nominal)
                elif stage == 2:
                    fail = attempt == 1
                    res = yield self.T(f"validation stage 2: parallel stress on {len(order)} cores, all offsets live",
                                       {"kind": "parallel", "spec": base}, order, live, vd, "fail" if fail else "pass",
                                       msg="mprime worker 5: FATAL ERROR: Rounding was 0.5 (no MCE, not attributable)")
                    if res != "pass":
                        clean = False
                        yield from self.hunt(live)
                        break
                elif stage == 3:
                    halves = (order[0::2], order[1::2]) if len(order) > 1 else (order,)
                    for name, half in zip("AB", halves):
                        yield self.T(f"Validation stage 3{name}: cores [{', '.join(map(str, half))}] loaded simultaneously, the other half idle at their offsets",
                                     {"kind": "parallel", "spec": base}, half, live, vd)
                elif stage == 4:
                    yield self.T(f"validation stage 4: load/idle transitions on {len(order)} cores, all offsets live",
                                 {"kind": "transitions", "spec": base}, order, live, vd)
                elif stage == 6:
                    yield self.T(f"validation stage 6: memory stress on {len(order)} cores, all offsets live",
                                 {"kind": "memory", "mb_per_core": 1024}, order, live, vd)
                elif stage == 7:
                    yield self.T(f"validation stage 7: soak (kernel error watch) on {len(order)} cores, all offsets live",
                                 {"kind": "soak"}, order, live, cfg["soak_duration_seconds"])
                self.log("info", None, f"Validation stage {stage} passed")
            if clean:
                s["validation_dirty"] = False
                self.log("info", None, "All validation stages passed in one clean pass")
                return

    def hunt(self, live):
        s = self.s
        cfg, rows, order = s["cfg"], s["rows"], s["order"]
        s["phase"] = {"kind": "hunting"}
        culprit = order[min(3, self.n - 1)]
        self.log("warn", None, "Validation stage 2 failed without attribution; starting a crash hunt (one core at its offset, the others at stock)")
        for c in order:
            out = "fail" if c == culprit else "pass"
            co = {k: (live[k] if k == c else 0) for k in order}
            res = yield self.T(f"crash hunt: core {c} at {live[c]}, others at stock ({spec_label(s['base_spec'])}, spectrum)",
                               {"kind": "single", "spec": s["base_spec"], "spectrum": True}, [c], co,
                               cfg["hunt_slot_seconds"] + 15, out, msg="mprime: FATAL ERROR: Rounding was 0.5")
            if res != "pass":
                rows[c]["best"] -= cfg["direction"] * cfg["fine_step"]
                rows[c]["current"] = rows[c]["best"]
                s["validation_dirty"] = True
                self.log("error", c, f"Crash hunt: core {c} failed at {live[c]}; backing off to {rows[c]['best']}. Validation restarts at stage 1")
                return
        self.log("warn", None, "Crash hunt found no culprit; repeating validation")

    def script(self):
        s = self.s
        cfg, order = s["cfg"], s["order"]
        s["phase"] = {"kind": "preflight"}
        self.log("info", None, "Preflight: checking the system at stock offsets (all-core memory + CPU stress)")
        stock = {c: 0 for c in order}
        while True:
            fail = self.preflight_fail
            res = yield self.T("preflight: all-core memory stress at stock offsets",
                               {"kind": "memory", "mb_per_core": 1024}, order, stock, 120,
                               "fail" if fail else "pass", msg="stressapptest: 3 miscompares at stock settings")
            if res == "pass":
                break
            self.preflight_fail = False
            self.log("error", None, "Preflight failed at stock offsets: stressapptest reported 3 memory miscompares")
            yield ("pause", "Preflight failed at stock offsets (stressapptest: 3 memory miscompares). "
                            "The system is unstable before any undervolt: fix RAM/EXPO first, then resume.")
            s["phase"] = {"kind": "preflight"}
        yield self.T(f"preflight: all-core CPU stress at stock offsets ({spec_label(s['base_spec'])})",
                     {"kind": "parallel", "spec": s["base_spec"]}, order, stock, 120)
        self.log("info", None, "Preflight passed: the system is stable at stock")
        s["phase"] = {"kind": "searching"}
        for c in order:
            yield from self.tune_core(c)
        if not cfg["auto_validate"]:
            s["unvalidated"] = "auto_validate is off, so no validation stage ran"
            return
        s["validated_once"] = True
        yield from self.validation()

    def new_session(self, cfg):
        sid = self.next_session
        self.next_session += 1
        order = sorted(c for c in (cfg["cores_to_test"] or range(self.n)) if c < self.n) or list(range(self.n))
        rng = random.Random(self.a.seed * 1000 + sid)
        self.limits = {c: rng.randint(-46, -14) for c in range(self.n)}
        self.limits[order[-1]] = -8  # one weak core
        rows = [{"core": c, "phase": "not_started", "current": 0, "best": None, "baseline": 0, "provisional": True,
                 "in_test": False, "crash_count": 0, "thermal_aborts": 0, "tested_s": 0, "hardening_tier": None}
                for c in range(self.n)]
        rec = {"id": sid, "created_at": now_ms(), "updated_at": now_ms(), "status": "running", "status_reason": None,
               "cpu_model": CPU_MODELS.get(self.n), "bios_version": "3854", "cores_done": 0, "cores_total": len(order),
               "cfg": cfg, "phase": {"kind": "preflight"}, "reason": None, "validation_dirty": False,
               "rows": rows, "tests": [], "order": order, "validated_once": False,
               "base_spec": {"backend": cfg["backend"], "mode": cfg["stress_mode"], "fft": cfg["fft_preset"]},
               "thermal_done": False, "crash_done": False, "confirm_fail_done": False,
               "curve_weak": set(order[3::4])}
        self.sessions.append(rec)
        self.s = rec
        self.log("info", None, f"Session {sid} started on {len(order)} cores")
        rec["script"] = self.script()
        self._advance(None)
        return sid

    # ----------------------------------------------------------------- owner actions
    def start(self, body):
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

    def pause(self):
        if not self.s or not self.act or self.act["kind"] not in ("test", "wait"):
            raise ApiError(409, "nothing is running")
        item = self._cancel_running("paused by owner")
        self._hold("pause", "Paused by the owner from the web UI", item)
        return {}

    def resume(self):
        if not self.s or not self.act or self.act["kind"] not in ("pause", "quarantine"):
            raise ApiError(409, "the session is not paused or quarantined")
        s, item = self.s, self.act["resume"]
        s["phase"], s["reason"] = s["saved_phase"], None
        s["status"], s["status_reason"] = "running", None
        self.log("info", None, "Session resumed by the owner; the interrupted test is re-planned")
        if item:
            self._start(item)
        else:
            self._advance(None)
        return {}

    def stop(self):
        if not self.s or self.s["status"] not in ("running", "paused", "quarantined"):
            raise ApiError(409, "no active session")
        s = self.s
        self._cancel_running("stopped by owner")
        s["status"], s["status_reason"] = "stopped", "Stopped by the owner"
        s["cores_done"] = sum(r["phase"] == "hardened" for r in s["rows"])
        for r in s["rows"]:
            r["in_test"] = False
        self.log("warn", None, f"Session {s['id']} stopped by the owner; every core is back at stock (offset 0)")
        self.act = None  # like zencurved: the stopped session stays in status for display
        self.bump()
        return {}

    # ----------------------------------------------------------------- dev jumps
    def jump(self, to):
        def reset(fresh_tools=False):
            if self.s and self.s["status"] in ("running", "paused", "quarantined"):
                self.s["status"], self.s["status_reason"] = "stopped", "Stopped by a dev jump"
            self.s, self.act, self.error_reason, self.down_until = None, None, None, 0.0
            self.boot_until = 0.0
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
        if to == "boot":
            reset(True)
            self.boot(fresh=True)
        elif to == "fetching_tools":
            reset(True)
            self.boot(fresh=True)
            self.boot_until = 0.0
        elif to == "idle":
            reset()
        elif to == "error":
            reset()
            self.error_reason = ("Secure Boot is enabled: kernel lockdown blocks the SMN debugfs. "
                                 "Disable Secure Boot in the BIOS setup and reboot.")
            self.log("error", None, f"Cannot operate: {self.error_reason}")
        elif to == "paused":
            reset()
            self.preflight_fail = True
            self.new_session(copy.deepcopy(self.config))
            ff(lambda: self.act["kind"] == "pause")
        else:
            preds = {
                "preflight": lambda: True,
                "search": lambda: sum(r["phase"] == "hardened" for r in rows()) >= min(2, self.n - 1)
                and any(r["phase"] == "fine_search" for r in rows()),
                "backoff": lambda: any(r["phase"].startswith("backoff") for r in rows()),
                "waiting": lambda: self.act["kind"] == "wait",
                "curve": lambda: self.act["kind"] == "test" and self.act["req"]["freq_cap_mhz"] is not None,
                "validating": lambda: phase() == "validating" and self.s["phase"]["stage"] >= 4,
                "hunting": lambda: phase() == "hunting",
                "complete": lambda: False,
                "complete_unvalidated": lambda: False,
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
                raise ApiError(400, f"unknown jump target {to!r}; one of: boot, fetching_tools, idle, error, paused, crash, "
                                    + ", ".join(preds))
            reset()
            cfg = copy.deepcopy(self.config)
            if to == "complete_unvalidated":
                cfg["auto_validate"] = False
            self.new_session(cfg)
            ff(preds[to])
            if to == "paused_owner":
                self.pause()
            elif to == "quarantined":
                c = next(r["core"] for r in rows() if r["phase"] == "coarse_search")
                item = self._cancel_running("quarantined")
                self._hold("quarantine", f"Core {c}: 3 crash-resumes in a row without a surviving test "
                                         f"(resume_crash_quarantine_threshold 3). Check cooling and RAM, then resume or stop.", item)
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

    def send_json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        if not raw.strip():
            return {}
        try:
            return json.loads(raw)
        except ValueError:
            raise ApiError(400, "body is not valid JSON")

    def authed(self):
        if self.headers.get("Authorization", "") != f"Bearer {TOKEN}":
            raise ApiError(401, "token required")

    def do_GET(self):
        self.route("GET")

    def do_PUT(self):
        self.route("PUT")

    def do_POST(self):
        self.route("POST")

    def route(self, method):
        if SIM.is_down():
            self.close_connection = True  # a rebooting machine answers nothing
            return
        url = urlsplit(self.path)
        path, q = url.path, parse_qs(url.query)
        try:
            if path == "/api/stream" and method == "GET":
                return self.stream()
            if path.startswith("/api/") or path.startswith("/dev/"):
                with SIM.cond:
                    result = self.api(method, path, q)
                    if method == "GET" and path != "/api/config":
                        result = SIM.garble(result)
                return self.send_json(200, result)
            if method != "GET":
                raise ApiError(404, "not found")
            return self.static(path)
        except ApiError as e:
            self.send_json(e.code, e.body)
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
                after = qint("after", 0, 0, 2**62)
                limit = min(qint("limit", 200, 1, 10**9), 1000)
                ev = SIM.events_after(after, limit)
                return {"events": ev, "next_after": ev[-1]["id"] if ev else after}
            if path == "/api/results":
                return self.results(qint("margin", 2, 0, 10))
            if path == "/api/sessions":
                keys = ("id", "created_at", "updated_at", "status", "status_reason", "cpu_model", "bios_version", "cores_done", "cores_total")
                for s in SIM.sessions:
                    if s.get("rows") is not None and s["status"] != "stopped":
                        s["cores_done"] = sum(r["phase"] == "hardened" for r in s["rows"])
                return {"sessions": [{k: s[k] for k in keys} for s in reversed(SIM.sessions)]}
            if path.startswith("/api/sessions/"):
                sid = path.rsplit("/", 1)[1]
                for s in SIM.sessions:
                    if str(s["id"]) == sid:
                        keys = ("id", "created_at", "updated_at", "status", "status_reason", "cpu_model", "bios_version", "cores_done", "cores_total")
                        return {**{k: s[k] for k in keys}, "cores": [dict(r) for r in s.get("rows", [])],
                                "tests": list(reversed(s["tests"][-200:]))}
                raise ApiError(404, f"session {sid} not found")
        if method == "PUT" and path == "/api/config":
            self.authed()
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
        if method == "POST" and path.startswith("/api/session/"):
            self.authed()
            action = path.rsplit("/", 1)[1]
            body = self.body()
            if action == "start":
                return SIM.start(body)
            if action in ("pause", "resume", "stop"):
                return getattr(SIM, action)()
        if path == "/dev/jump" and method in ("GET", "POST"):
            return SIM.jump(q.get("to", [""])[0])
        raise ApiError(404, "not found")

    def results(self, margin):
        s = SIM.s
        if not s:
            raise ApiError(404, "no session")
        complete = s["status"] == "completed" and not any(r["provisional"] for r in s["rows"] if r["core"] in s["order"])
        rows, lines = [], []
        for r in s["rows"]:
            if r["core"] not in s["order"]:
                continue
            v = r["best"] if r["phase"] == "hardened" else None
            rec = None if v is None else (min(v + margin, 0) if v < 0 else max(v - margin, 0))
            rows.append({"core": r["core"], "phase": r["phase"], "validated": v, "provisional": r["provisional"],
                         "recommended_bios": rec})
            lines.append(f"Core {r['core']}: {rec if rec is not None else '(not finished)'}")
        head = [f"zencurve session {s['id']}: {s['cpu_model']}, BIOS {s['bios_version']}",
                f"Curve Optimizer per core, margin {margin} toward 0" + ("" if complete else " (PROVISIONAL: validation not finished)")]
        return {"session_id": s["id"], "complete": complete, "margin": margin, "cores": rows,
                "text": "\n".join(head + lines) + "\n"}

    def stream(self):
        raw = self.headers.get("Last-Event-ID")
        try:
            last = int(raw) if raw is not None else None
        except ValueError:
            last = None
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
        self.send_header("Cache-Control", "no-store")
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
    p.add_argument("--verbose", action="store_true", help="log every request")
    a = p.parse_args()
    if not 1 <= a.cores <= 256:
        p.error("--cores must be 1-256")
    SIM = Sim(a)

    def ticker():
        while True:
            time.sleep(0.2)
            with SIM.cond:
                SIM.tick()

    threading.Thread(target=ticker, daemon=True).start()
    srv = Server((a.host, a.port), Handler)
    print(f"zencurve mock: http://{a.host}:{a.port}/  (token: {TOKEN}, {a.cores} cores, speed x{a.speed:g})", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
