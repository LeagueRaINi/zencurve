# zencurve: design

A bootable USB image (memtest-style) that finds per-core Curve Optimizer offsets for AMD
Zen 3/4/5 CPUs unattended, validates them as a set, and reports the values to enter in the
BIOS. Status and control over a keyboard UI on the PC's own screen (tty1) and a web UI on
the LAN.

Phase 1 scope: Curve Optimizer (negative, and positive for cores unstable at 0). Curve
Shaper is only set to 0 during sessions and test runs and checked once for whether the CPU
acts on it; it is not tuned. Out of scope: RAM overclocking, writing BIOS settings, Secure
Boot, Wi-Fi.

## 1. Decisions

| Decision | Choice | Why |
|---|---|---|
| Tuner | Rust port of linux-corecycler's tuner (GPL-3.0-or-later, credited in NOTICE) | Proven search/attribution/validation logic, one program, no Python/Qt |
| Image | mkosi, Debian trixie + trixie-backports kernel (>= 6.15) | Boring, glibc for mprime, firmware packages; 6.15 for the SMN debugfs |
| Secure Boot | Must be off | No out-of-tree module, no lockdown, no MOK enrollment |
| SMU access | Kernel SMN debugfs (`amd_smn_debugfs_enable`) | Serialized with the kernel's own SMN users (k10temp) by `smn_mutex`; raw PCI-config access would race them |
| GPU | `modprobe.blacklist=amdgpu,radeon,nouveau`; console on the firmware framebuffer | A headless tuner needs no GPU driver; nothing can power the card down (the BACO lesson) |
| Stress tools | mprime + y-cruncher fetched on first boot (pinned URL + sha256, cached on the data partition); stressapptest from Debian | Published images carry no third-party binaries |
| Recovery | systemd pets the sp5100/FCH hardware watchdog; optional ESP32-S3 supervisor for cold power cycles | Warm reset covers OS hangs; cold cycle covers POST hangs and wedged devices |

## 2. Invariants

Every slice upholds these; each is backed by a test where it can be.

- **I1 BIOS numbering.** Cores are [`CoreId`]: the index the BIOS shows in its per-core
  Curve Optimizer menu. Linux CPU numbers never leave zc-hw/zc-stress internals.
- **I2 Write-ahead.** Before the first SMU write of a test, the store durably holds a
  pending row (full `TestRequest`, boot id, start time). The test's report and the tuner's
  new snapshot are committed in one transaction that also deletes the pending row. A
  pending row at startup means the previous test never finished: build `CrashEvidence`
  and call `Tuner::recover` before anything else.
- **I3 Evidence before policy.** Crash attribution follows upstream's priority list
  (kernel MCE forensics, hunt slot, single in-test core, CO journal, else isolated crash
  hunt). A guess is never written.
- **I4 Controller isolation.** `zencurved.service` has `Delegate=yes`. At startup the
  daemon moves itself (all threads) into `<own cgroup>/ctl` and enables cpuset for the
  subtree; stress payloads run under `<own cgroup>/test` (zc-stress containment root) with
  a cpuset of exactly the stressed cores' CPUs and die with the test (`cgroup.kill`).
  During a test, `ctl`'s cpuset excludes every CPU of every stressed core. The process
  that judges a test never executes on a core under test (the 17:39 lesson: the judge was
  corrupted). The containment helper is the daemon binary itself (hidden subcommand), so
  the image ships one binary. The fence is set before a test's offsets are applied and
  lifted only after they are reverted. Accepted limitations: in all-core validation
  stages every core is stressed and `ctl` keeps all CPUs (an empty cpuset means
  "inherit"); in per-core validation stages the unstressed cores, where `ctl` runs, hold
  their tuned offsets. There the judge relies on the recovery ladder (I6) and on the
  persisted state, not on isolation. The machine's console (`zencurve-console.service`, a
  separate unit next to the daemon in `zencurve.slice`) follows `ctl`: the daemon sets its
  `AllowedCPUs=` to `ctl`'s CPUs with every fence (`systemctl set-property --runtime`, so a
  restarted console keeps it) and clears it when the fence is lifted. Other system
  services (journald, networkd, the tty2 shell) are not fenced.
  The unit uses `DelegateSubgroup=ctl`, so a restarted daemon starts inside `ctl`.
- **I5 Total outcomes.** Every external result (exit code, signal, parse, timeout, stall,
  I/O error) maps to exactly one `Verdict`. `Verdict`/`Command` matches are exhaustive,
  never `_ =>`. No `unwrap`/`expect` on external data. A `WorkloadRunner` returns a report
  for every request.
- **I6 Recovery ladder.** Daemon hang: systemd `WatchdogSec` restarts it (resume path,
  `rebooted = false`). Kernel hang: systemd stops petting the hardware watchdog, board
  resets. Panic/oops/soft lockup: kernel reboots after 10 s. POST hang or no return within
  the supervisor's boot grace: ESP32 cold power cycle.
- **I7 Fail closed.** No readable CPU temperature: refuse to stress. Unknown CPU
  generation or unreadable CO: refuse to start. CO write read-back mismatch: stop the test
  as `Apparatus`, revert to baseline.
- **I8 No silent stops.** Every pause, quarantine or stop persists a reason, shows it on
  the console and in the UI, and the daemon keeps serving the UI afterwards.
- **I9 Results are final only after validation.** The UI marks per-core values as
  provisional until the session completes all validation stages. The final table lists
  BIOS core numbers, the validated offset, and the recommended BIOS value (default margin
  3 toward the offset the core started the session with, which is zero unless the session
  inherited the BIOS's values; adjustable in the UI). A stability failure of one core in
  the owner's own test run on the same machine and BIOS counts as if the session had
  found it: the validated offset is capped one count short of it, which only moves it
  toward safety and needs no validation again, and the core says why.
- **I10 Fans are the owner's choice, and the BIOS's whenever zencurved is not running.**
  zencurve writes a fan or pump header only when the owner set it to a fixed duty or a
  temperature curve; any other header is never written, not even to probe it. Set headers
  follow their setting for as long as the daemon runs. When it stops for any reason (clean
  exit, crash, restart, power action) they return to the mode the BIOS left them in;
  `ExecStopPost` does that for a daemon that died. A curve whose sensors cannot be read
  drives its header at 100 %. A pump header is never driven below 20 % (a header named
  pump or AIO, or one that ever spun, counts as one; curves included). A header that is
  commanded to spin, was spinning, and reads 0 RPM for 10 s pauses the session with that
  reason.
- **I11 Nothing crosses machines.** Everything that was learned on or chosen for one
  machine (sessions, offsets, tuner config, fan settings, the fan kernel option) belongs
  to that machine's profile and is used only when the same board and the same CPU boot
  the stick again. On any other machine it is kept, readable as history, and never
  applied. A CPU that cannot be proven to be the same one (same board and model, no
  serial number, different per-core ratings) pauses the session and the owner decides.
  Paired devices and downloaded tools belong to the stick.

## 3. Architecture

```text
 USB stick
 ├── ESP (FAT32): EFI/BOOT/BOOTX64.EFI = UKI (kernel + initrd + cmdline), no bootloader
 ├── root (erofs, read-only): Debian minimal + zencurved
 ├── exchange (FAT32 "ZENCURVE", in the image): tools/ the owner may fill for offline use;
 │     readable copies of results, test runs and diagnostics (mounted only to write them)
 └── data (ext4, created by systemd-repart on first boot, rest of the stick up to 16 GiB)
       /var/lib/zencurve/{zencurve.db, tools/, devices.json}   /var/log/journal (persistent)

 zencurved (root, systemd Type=notify, Restart=always)
 ├── orchestrator thread ── zc-tuner (pure state machine)
 │                      ├── zc-store (SQLite, write-ahead)
 │                      ├── zc-smu → zc-hw::smn (CO get/set)
 │                      └── zc-stress (WorkloadRunner: mprime, y-cruncher, stressapptest)
 ├── telemetry thread ── zc-hw (hwmon, cpufreq, RAPL) + zc-hw::kernel (MCE from journal)
 ├── supervisor thread ── zc-supervisor (ESP32 heartbeat, optional)
 ├── HTTP :80 (axum) ── JSON API + SSE + embedded static web UI (web/)
 └── HTTP on /run/zencurve/local.sock ── the same API for the machine's own console

 zencurve-console (root, tty1, Restart=always) ── keyboard UI over local.sock: status,
                   pairing QR + code, session control, test runs, results, log
```

### Crates

| Crate | Owns | Depends on |
|---|---|---|
| `zc-core` | Shared types and capability traits (`CoControl`, `TelemetrySource`, `KernelEvents`, `WorkloadRunner`) | - |
| `zc-hw` | SMN debugfs access; topology (CoreId <-> CPUs); telemetry (k10temp, hwmon, cpufreq, RAPL); kernel event reader (journal/kmsg MCE decode, previous-boot forensics); boot id | core |
| `zc-smu` | SMU mailbox over SMN; per-generation command tables; CO get/set; core-slot map (harvested cores); CO range | core, hw |
| `zc-stress` | Backends (mprime, y-cruncher, stressapptest, and `zencurve` for zc-torture): config, launch, output parsing, error classes; runner with cgroup containment, thermal guard, MCE watch, stall detection, spectrum/transition/soak profiles; tool fetcher (pinned URL + sha256) | core, torture |
| `zc-torture` | zencurve's own workload (binary `zc-torture`, backend `zencurve`): one pinned worker per CPU on a seeded schedule of bursts and idles (boot, chatter, ramp and wake patterns; wake: one thread of a core at a time wakes from deep idle into a short burst; SMT siblings in and out of phase); burst kernels of different electrical character at every vector width the CPU has, plus `sweep`, a dependent-load walk through L1, L2, L3 and a table larger than L3; every block compared with an answer embedded at build time; per-burst clock (APERF) and idle-state evidence; line protocol and exit codes for the backend | - |
| `zc-tuner` | Port of linux-corecycler's tuner: config, per-core state machine, test order, crash penalty and attribution, apparatus breaker, hardening tiers, validation stages 1-7, crash hunt, quarantine | core |
| `zc-store` | SQLite schema + migrations, write-ahead pending row, test log, events, sessions, results | core, tuner |
| `zc-sim` | Simulated CPU for tests and `zencurved --simulate`: `CoControl`, `TelemetrySource`, `KernelEvents`, `WorkloadRunner` with hidden per-core limits and crash injection | core |
| `zc-supervisor` | ESP32 serial protocol client, device discovery, heartbeat | core |
| `zencurved` | Daemon: orchestrator loop, isolation cgroups, sd_notify watchdog, HTTP API (LAN and the local socket), embedded web UI | all |
| `zc-console` | `zencurve-console`, the keyboard UI on tty1 (ratatui): talks to the daemon only through its HTTP API over the local socket | - |

### zc-tuner API (contract for the daemon)

```rust
pub struct Tuner { /* ... */ }

impl Tuner {
    /// New session. `baselines`: each core's offset at session start (stock = 0).
    /// `stock`: the stock check this machine passed before, if the daemon holds one for
    /// the machine as it is now; with the same baselines the session takes it over
    /// instead of repeating the preflight and the stock benchmark.
    pub fn new(cfg: TunerConfig, topo: &Topology, co_range: RangeInclusive<CoOffset>,
               baselines: BTreeMap<CoreId, CoOffset>, stock: Option<StockCheck>)
               -> Result<Tuner, ConfigError>;
    /// Some once this session's preflight and stock benchmark finished (or were taken
    /// over); the daemon keeps it for the machine's next session.
    pub fn stock_check(&self) -> Option<StockCheck>;
    pub fn from_snapshot(snap: TunerSnapshot, topo: &Topology) -> Result<Tuner, SnapshotError>;
    /// Serializable full state; persisted after every record/recover (I2).
    pub fn snapshot(&self) -> TunerSnapshot;
    /// What to do next. Deterministic for a given state. Calling it again without a
    /// record() returns the same Run request (same id).
    pub fn next(&mut self) -> Command;
    /// Feed the report of the outstanding Run request (report.test_id must match).
    /// `RecordOutcome { narrative, charged }`: `charged` is the core the tuner held
    /// responsible (and backed off), None when nobody was charged.
    pub fn record(&mut self, report: &TestReport) -> RecordOutcome;
    /// After a crash mid-test (store had a pending row).
    /// `RecoverOutcome { narrative, crash, charged }`.
    pub fn recover(&mut self, evidence: &CrashEvidence) -> RecoverOutcome;
    /// Owner actions.
    pub fn pause(&mut self, reason: &str);
    pub fn resume(&mut self);
    /// The owner's "check performance again" on a completed, validated session, and its
    /// cancel before the verdict (true: complete again with the results from before).
    pub fn check_performance(&mut self) -> Result<(), String>;
    pub fn cancel_performance_check(&mut self) -> bool;
    /// Read model for console and UI.
    pub fn status(&self) -> TunerStatus;
}

pub enum Command {
    Run(TestRequest),
    /// Cooldown or settle time (thermal retry); the daemon sleeps, then calls next().
    Wait { duration: Duration, reason: String },
    Paused { reason: String },
    Quarantined { reason: String },
    Complete { profile: BTreeMap<CoreId, CoOffset> },
}

pub struct Narrative { pub level: Level, pub core: Option<CoreId>, pub message: String }
```

`TunerStatus` carries: session phase (searching / validating stage N of M / hunting /
paused / quarantined / complete) with its reason, the outstanding request, the benchmark
results (stock, tuned, the margin between validated and benchmarked values), and per
core: phase, current, best, provisional flag, crash count, thermal aborts, cumulative test
time, hardening tier.

### Daemon loop

```text
startup:
  store.open; topology; smu (refuse on unsupported, I7); revert every core to baseline
  if store.pending() -> evidence (kernel.previous_boot, mce, boot ids) -> tuner.recover
                     -> store.finish_recovery(snapshot)   (one transaction, clears pending)
start (owner):
  stock = store.stock_check(machine, fingerprint)   (none after a BIOS update, with
          another memory speed or CPU: the proof is for the machine as it was)
  tuner = Tuner::new(cfg, topo, range, baselines, stock)
loop:
  after every record: if tuner.stock_check() just appeared -> store.set_stock_check
  match tuner.next():
    Run(req)        -> store.begin_test(req, boot)  [durable]
                    -> apply req.co to every core, read back (mismatch: Apparatus, revert)
                    -> ctl cpuset := all CPUs minus req.stressed CPUs
                    -> report = runner.run(req, ...)
                    -> ctl cpuset := all CPUs; revert every core to baseline
                    -> tuner.record(report); store.finish_test(report, snapshot, narrative)
    Wait{d, why}    -> cancellable sleep
    Paused / Quarantined -> revert to baseline, persist reason, idle until owner acts
    Complete{p}     -> revert to baseline, persist results, idle
```

## 4. Persistence (zc-store)

`/var/lib/zencurve/zencurve.db`, WAL, `synchronous=FULL`, migrations by version table.
Settings that must work without the database live in files next to it:
`machines/<key>/{fans.json, config.json, kernel-option}` per machine (I11) and
`devices.json` for the stick.

| Table | Content |
|---|---|
| `machines` | id, key, name, board (vendor, name, id and how strong it is), cpu (model, family/model/stepping, id kind, id), first/last seen; the stock check it passed (the tuner's `StockCheck`, when, and the fingerprint of BIOS version, memory speed and CPU it holds for) |
| `sessions` | id, machine, created/updated, status, status_reason, config_json, cpu_model, bios_version, kernel, snapshot_json (TunerSnapshot), the machine's fingerprint (BIOS, memory speed, CPU) its values hold for |
| `pending_test` | at most one row: session, request_json, boot_id, started_at |
| `test_log` | every finished test: session, request_json, report_json (or crash_json), verdict kind, core(s), offset(s), started/ended, the core a recovered crash was charged to |
| `checks` | the owner's test runs: machine, request, every core's value before it (restored after it), state, reason, steps, the boot and BIOS version it ran in; a `running` row is its write-ahead record (a crash is recorded on the next boot) |
| `events` | narrative log: id, session, at, level, core, message |
| `mce_events` | decoded machine checks with boot id and attribution |

## 5. HTTP API (zencurved, port 80)

Reads are open on the LAN. Control needs a paired device: the console shows a pairing code
as QR and text, the browser derives a per-device key from it, and every control request
carries an HMAC over method, target, counter, the daemon's clock and body (`docs/api.md`,
Auth), so a request is good once and only for two minutes. The code and
the key never cross the network. Plain HTTP stays: no certificate is trusted for a LAN
address, so this protects against other LAN hosts and passive sniffing, not against an
attacker who rewrites the page in transit. The device key lives in the browser's storage
for an HTTP origin (the machine's LAN address), so a LAN host that takes that address
while the stick is unplugged and gets the owner to open it can read the key; keys expire
after 30 days without use and can all be dropped at the machine. No service worker, push
or install prompt for the same reason; the UI ships a web manifest and icons for a
home-screen shortcut only.

The machine's own console (`zencurve-console` on tty1) uses the same API over a Unix
socket, `/run/zencurve/local.sock`: mode 0600, owned by root, and the daemon serves only
peers whose user id (`SO_PEERCRED`) is its own or root. A request on that socket counts as
the owner at the machine and needs no pairing and no signature. That gives nothing away:
whoever sits at the console already has a root shell on tty2 (Alt+F2, autologin) and with
it `devices.json`, the database and the hardware; the socket is not reachable from the
network. The pairing code and the paired devices' names are served on it
(`GET /api/console`) and never over TCP.

| Method | Path | Body / result |
|---|---|---|
| GET | `/api/status` | session phase + reason, outstanding test (label, workload, cores, started, duration), per-core rows, telemetry, supervisor, watchdog |
| GET | `/api/stream` | SSE: `status` every second, `event` per narrative line |
| GET | `/api/results` | per core: validated offset, provisional flag, recommended BIOS value; margin as query param `?margin=2` |
| GET | `/api/events?after=<id>&limit=<n>` | narrative log page |
| GET | `/api/telemetry?from&to&points` | telemetry history: 1 s for the last hour (memory), 5 s for 14 days (`telemetry.db`), downsampled by the server; the boots in the range |
| GET | `/api/sessions`, `/api/sessions/{id}` | session list / detail with per-core history |
| GET | `/api/system` | topology, CPU, BIOS, kernel, tool status, network addresses, this machine's profile |
| GET/PATCH | `/api/machines`, `/api/machines/{id}` | every machine this stick has run on, with its totals (PATCH signed: name) |
| POST | `/api/machine` | signed: answer "same CPU or a new one" when it cannot be proven |
| DELETE | `/api/machine/stock-check` | signed: forget that this machine passed its stock check (the next session runs it again) |
| GET | `/api/diagnostics` | signed, `text/plain`: the `zencurved probe` report, daemon state, the journal's last lines of this boot and the one before, kernel warnings |
| GET/PUT | `/api/config` | TunerConfig for the next session (PUT signed) |
| POST | `/api/session/start` `/pause` `/resume` `/stop` | signed |
| POST | `/api/session/check-performance` | signed: a completed session measures its tuned values again (tuned benchmark, clock check) and completes again |
| POST/DELETE | `/api/check` | signed: the owner's own test run (chosen cores, offsets, load, minutes) outside any session; stop it |
| GET | `/api/checks` | this machine's test runs, newest first, and every core's current value |
| POST | `/api/session/cores/{core}` | signed: exclude, include, retest from an offset |
| POST | `/api/session/options` | signed: power off when the session completes |
| POST | `/api/power` | signed: reboot / power off (pauses, disarms the supervisor first) |
| GET/PUT | `/api/fans` | fan and pump headers: RPM, duty, BIOS / fixed duty / temperature curve, sensors (PUT signed) |
| POST | `/api/fans/{id}/identify` | signed: 8 s at full speed, to find which header is which |
| POST | `/api/pair` | open: turn a pairing code into a device key |
| GET/PATCH/DELETE | `/api/devices`, `/api/devices/{id}` | signed: list, rename, revoke |
| POST | `/api/devices/pairing` | signed: a paired device registers a code for another one |

## 6. Image (mkosi)

- Debian trixie, kernel from trixie-backports (>= 6.15), UKI as `EFI/BOOT/BOOTX64.EFI`.
- Root: read-only erofs. Data: ext4 partition created/grown by systemd-repart on first
  boot (label `zencurve-data`), mounted at `/var/lib/zencurve` and `/var/log/journal`; it
  is the only copy of live state. Exchange: FAT32 partition `zencurve-exchange` (Microsoft
  basic data, label `ZENCURVE`) built into the image, never in fstab; the daemon mounts it
  only between tests to install tools the owner copied there and to write readable copies,
  and unmounts it at once (FAT has no journal, and testing resets the PC).
- Kernel command line: `amd_smn_debugfs_enable modprobe.blacklist=amdgpu,radeon,nouveau
  panic=10 softlockup_panic=1 loglevel=3 efi_pstore.pstore_disable=1`;
  sysctl `kernel.panic_on_oops=1`.
- systemd: `RuntimeWatchdogSec=20s`, `RebootWatchdogSec=2min`; journald persistent;
  networkd DHCP on every wired NIC; avahi publishes `zencurve.local`.
- Services: `zencurved.service` (Type=notify, WatchdogSec=60, Restart=always). The daemon
  fetches/verifies missing stress tools itself at startup (progress in the UI; no session
  starts until they verify). It starts before the network is up: it waits for a default
  route and for the download hosts to resolve before the first attempt (the tools show
  "waiting for network" meanwhile), and retries a failed download after 10 s, 20 s, 40 s
  and then every minute. `zencurve-console.service` on tty1 (no login there; it needs the
  data partition, like the daemon); root shell on tty2 for debugging.
- Daemon CLI: `zencurved` (serve), `zencurved --simulate` (zc-sim instead of hardware, state
  under a given directory), `zencurved probe` (read-only hardware report for smoke tests;
  the same report is the first part of `GET /api/diagnostics`).
- Packages: minimal: systemd, systemd-resolved, avahi-daemon, kmod, stressapptest,
  ca-certificates, NIC firmware (firmware-realtek, firmware-misc-nonfree), dmidecode.

## 7. ESP32-S3 supervisor (optional)

Hardware: ESP32-S3 on a USB header of the PC. Two optocouplers (PC817) in parallel with
the case's power and reset switches (front-panel header), one optocoupler sensing the
power LED. Firmware in Rust (esp-hal, no_std), USB-Serial-JTAG as the serial link.

Protocol: text lines, `\n`-terminated, host -> device / device -> host.

| Host | Device reply | Meaning |
|---|---|---|
| `HELLO <host-version>` | `HELLO <fw-version> <power:on/off>` | session start |
| `ARM <timeout_s> <boot_grace_s>` | `OK` | heartbeat lost for timeout_s: cold cycle; after a cycle wait boot_grace_s for HELLO, else cycle again (max 3 in a row, then stay off) |
| `HB <seq>` | `OK <seq>` | heartbeat |
| `DISARM` | `OK` | stop supervising (clean shutdown, pause) |
| `CYCLE` | `OK` | cold power cycle now |
| `LAST` | `LAST <unix-or-uptime> <reason>` / `LAST none` | last action taken, for crash evidence |

Cold cycle: hold power 6 s (forced off), wait 5 s, press 0.5 s, confirm via power LED.

## 8. Testing

- zc-tuner: port of upstream's transition-spec sweep and invariants (every phase x outcome
  x offset scenario), property tests, scenario runs against zc-sim.
- zc-sim: deterministic seeds; crash injection drops the in-flight request and drives
  `recover()` like a reboot.
- zc-hw / zc-smu: fake SMN backend emulating the mailbox; fixtures captured from a real
  7700X (sysfs topology, MCE lines).
- zc-stress: fixtures of backend output; fake binaries for exit codes, signals, stalls,
  instant exits; the `zencurve` backend against the real zc-torture with injected faults.
- zc-torture: every path of every kernel against the embedded answers; the reference
  regenerates the checked-in table; schedule reproducible from its seed; the binary's
  exits (clean at its duration, injected fault, injected stall, bad arguments) and its
  idle share.
- zencurved: `--simulate` end to end (crash = process exit + restart with a new simulated
  boot id).
- Hardware: boot the image on the 7700X.
