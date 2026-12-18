<p align="center">
  <img src="assets/banner.svg" alt="zencurve: unattended Curve Optimizer tuning for AMD Ryzen, from a USB stick" width="100%">
</p>

zencurve is a bootable USB image that finds stable per-core Curve Optimizer offsets for an
AMD Ryzen CPU, unattended. It tests each core, survives the crashes that testing causes,
validates the result as a set, measures what you gained, and tells you what to enter in the
BIOS. You watch and control it from the PC's own screen and keyboard, or from a phone or
another PC on your LAN.

> [!WARNING]
> **Pre-release.** Developed on a Ryzen 7 7700X, where full tuning sessions have completed.
> Values from an earlier version passed every test there and still crashed Windows; one of
> them later failed Prime95 AVX2 at a large FFT size that the earlier validation never
> reached. Validation now runs every Prime95 and y-cruncher stage for one full pass of its
> test set, but how well results carry over to other operating systems is still being
> confirmed. Treat the results as a starting point and test them in the system you use.
> Undervolting crashes a PC by design: do not run this on a machine with unsaved work.

<p align="center">
  <img src="docs/img/status-desktop.png" alt="Status screen on a desktop browser: the current test, live telemetry and one offset track per core" width="100%">
</p>
<p align="center">
  <img src="docs/img/status-phone.png" alt="Status screen on a phone during a validation stage with all cores under load" width="31%">
  <img src="docs/img/results-phone.png" alt="BIOS entry sheet with the final value per core and the benchmark gain" width="31%">
  <img src="docs/img/cooling-phone.png" alt="Fan curve editor" width="31%">
</p>

## What it does

- **Searches per core**, coarse then fine, then confirms and hardens each offset with
  different workloads: Prime95 SSE and AVX2 with small, large and huge FFTs, y-cruncher,
  frequency-capped points along the curve, and zencurve's own workload of short verified
  bursts that wake cores from deep idle the way a desktop does. Every Prime95 and
  y-cruncher stage runs until it has completed one full pass of its test set (every FFT
  size), not for a fixed time. Tests with idle in them run with the cores asked for their
  top clock at once, like Windows' High performance power plan.
- **Handles weak cores.** A core that is unstable even at 0 (for example with a boost
  override) gets the smallest positive offset that makes it stable instead of none.
- **Recovers from crashes on its own.** The test that was running is recorded before any
  offset is applied, so after a reboot the tool knows what failed, backs that core off and
  continues.
- **Checks the machine first.** A stock-settings stress pass comes before tuning; if the
  PC is unstable without any offset, it stops and says to fix RAM or EXPO first.
- **Validates everything together.** Results stay marked provisional until all cores pass
  the all-core, load-transition, memory and soak stages with every offset applied. If a
  later test fails a core at its result, that value is marked not final, and **Validate
  again** re-runs validation from the existing results, backing off only what fails.
- **Measures the gain.** A benchmark runs at stock before the search and with the final
  offsets after it, per core and all cores together. For a core that gained far less than
  the others, it checks whether a shallower offset is actually faster and recommends that.
- **Runs any test you choose.** Pick cores, offsets (positive ones too), a workload or the
  benchmark, the power plan and the duration, or one full pass; for Prime95 also the time
  per FFT size or a single FFT size. A one-tap recheck runs the result sheet's values
  again.
- **Writes nothing permanent.** Offsets are applied through the CPU's SMU and are gone
  after a reboot. You enter the final values in the BIOS yourself. Other disks in the PC
  are never written.
- **Two ways to control it.** A keyboard UI on the PC's own screen, and a web UI on your
  LAN (installable as an app) with live status, telemetry history, per-core results and
  the BIOS entry sheet. Phones pair by scanning the QR code on the tuner's screen. Both can
  restart the PC straight into its BIOS setup.
- **Shows the CPU's own ranking.** Each core's factory rating (the preferred-core order
  Windows and Linux use for light work) is shown next to its result; cores with equal
  ratings share a rank.
- **Optional cooling control.** Fan and pump headers can follow a fixed duty or a
  temperature curve while it runs.
- **Remembers machines.** Sessions, settings and results are kept per board and CPU, so
  one stick can serve several PCs.

## Requirements

- An AMD Ryzen CPU with per-core Curve Optimizer (see the table below) on a UEFI board
- Secure Boot disabled (the image is not signed)
- A USB stick of 1 GB or more (an internal or USB-attached SSD works too)
- The stress tools (Prime95, y-cruncher): downloaded and verified on the first boot over a
  wired network with DHCP and internet access or, for a PC without internet, copied
  beforehand from any PC onto the stick's ZENCURVE drive (image/README.md, "Using zencurve
  without internet"). Afterwards the PC's own screen and keyboard are enough; a network
  adds the web UI.

| Family | Parts | Why zencurve trusts its SMU |
|---|---|---|
| Zen 3 | Ryzen 5000 desktop (Vermeer), except the 5800X3D | linux-corecycler field reports (5600X) |
| Zen 3 | Ryzen 5000G APUs (Cezanne) | linux-corecycler field reports (5600GE) |
| Zen 4 | Ryzen 7000 desktop including X3D, and mobile HX (Raphael) | disassembly of the 7700X's SMU firmware |
| Zen 5 | Ryzen 9000 desktop including X3D, and mobile HX (Granite Ridge) | linux-corecycler, developed on a 9950X3D |

The SMU commands come from ZenStates-Core and linux-corecycler. zencurve writes to a CPU's
SMU only when it has been analysed or reported working in the field. It refuses every other
Zen 3/4/5 part, saying "this CPU's SMU has not been analysed yet": the 5800X3D, Ryzen
6000, 7040/8040 and 8000G APUs, Ryzen AI 300 and AI Max, and Threadripper 5000/7000/9000. It also
refuses to start on a CPU or core layout it does not recognise instead of guessing. Zen 2
and older have no Curve Optimizer.

## Quick start

1. Download `zencurve-<version>.img.xz` (or the uncompressed `.img`) and its `.sha256`
   from the release and check the hash.
2. Write the image to a USB stick with [Rufus](https://rufus.ie), balenaEtcher or Raspberry
   Pi Imager, which take the `.xz` directly, or with `xzcat … | dd`. Everything on the
   stick is erased. If Windows offers to format it afterwards, cancel. Multi-boot sticks
   such as Ventoy do not work: the image needs the stick's own partition table.
3. In the BIOS, set Curve Optimizer to 0 on all cores and turn Secure Boot off.
4. Boot the stick from its UEFI entry. The screen shows the tuner's address and a pairing
   QR code.
5. Press **S** on the PC's keyboard to start, or scan the code (or open the address and type
   the code) and press **Start** in the web UI.
6. When the session is complete and validated, enter the values from the Results sheet in
   the BIOS. A safety margin of 2 toward zero is already applied; you can change it.

A full run takes many hours (validation alone is about an hour per core). Most unstable
offsets only produce a wrong result, which the tuner catches without a restart; when an
offset is deep enough to crash the PC, the watchdog restarts it and the session continues
by itself. It can be paused at any time, also across a reboot into another system, and
continued later.

Flashing, BIOS settings and the console are described in [image/README.md](image/README.md).

## Remote control and security

The UI is served over plain HTTP on your LAN, because no certificate can be trusted for a
LAN address. Status is readable by anyone on that network. Control needs a paired device:
the pairing code travels by QR code or keyboard, never over the network, and every command
is signed. This protects against other devices on the LAN and against sniffing. It does
not protect against someone who can alter traffic in transit. Details and limits are in
[DESIGN.md §5](DESIGN.md#5-http-api-zencurved-port-80). The keyboard UI on the PC's own
screen needs no pairing: whoever sits at that keyboard can already open a root shell.

## Optional hardware

An ESP32-S3 wired to the power and reset headers can power-cycle a PC that hangs so hard
that the built-in watchdog cannot reset it. Wiring, parts and firmware:
[firmware/esp32-supervisor](firmware/esp32-supervisor/README.md).

## Building

```sh
cargo test --workspace          # Linux; some tests need root and cgroup v2
sudo bash image/build.sh        # builds the USB image with mkosi on Debian/Ubuntu or WSL
cargo run -p zencurved -- --simulate /tmp/zc-sim --listen 127.0.0.1:8080
```

The last line runs the daemon against a simulated CPU and prints a pairing link, so the
web UI can be tried without any hardware; `cargo run -p zencurved -- --help` lists the
files that make the simulation crash, stall fans or overheat.

## Documentation

| Document | Content |
|---|---|
| [DESIGN.md](DESIGN.md) | Architecture, invariants, persistence, recovery |
| [docs/api.md](docs/api.md) | HTTP API, pairing and request signing |
| [image/README.md](image/README.md) | Building, flashing, BIOS requirements, partitions, boot test |
| [firmware/esp32-supervisor](firmware/esp32-supervisor/README.md) | The optional hardware supervisor |
| [web/dev/README.md](web/dev/README.md) | Working on the web UI against a mock server |

## License and credits

GPL-3.0-or-later, see [LICENSE](LICENSE) and [NOTICE](NOTICE). The tuner logic, stress
backends and SMU command tables are ports of
[linux-corecycler](https://github.com/Daaboulex/linux-corecycler) by Daaboulex, which
builds on CoreCycler, ryzen_smu and ZenStates-Core. Prime95 and y-cruncher are downloaded
from their authors at first boot and are not part of this repository.

The image is built from Debian packages, each under its own license. Every release lists
them with their exact versions in `zencurve-<version>.manifest.json`; their source code is
available from Debian at those versions ([snapshot.debian.org](https://snapshot.debian.org)),
and on request (open an issue) we provide it for every release we publish.
