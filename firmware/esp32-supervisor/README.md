# zencurve ESP32-S3 supervisor

Optional hardware watchdog for the tuning PC (DESIGN.md §7). The ESP32-S3 sits on a USB
port of the PC and presses the case's power button through an optocoupler when the
daemon's heartbeat stops: it can recover hangs the board's own watchdog cannot (POST
hangs, wedged devices, a board that resets but never comes back).

Cold cycle: hold power 6 s (forced off), wait 5 s, press 0.5 s, confirm by the power LED.
After a cycle it waits the boot grace for the daemon's `HELLO`; without one it cycles
again, at most 3 times in a row, then forces the PC off and leaves it off.

## Power: the ESP must stay powered while the PC is off

The ESP has to press the power button while the PC is **off**. If its USB port loses power
in S5 (soft-off), the ESP dies during the 6 s hold and the PC stays off for good (`LAST`
then reads `in-progress` once the ESP is powered again). Pick one:

- **USB with standby power**: in the BIOS, disable ErP (ASUS: *Advanced > APM
  Configuration > ErP Ready = Disabled*) so USB ports stay powered in S5. Check it: shut the
  PC down; the ESP board's power LED must stay lit.
- **5VSB**: power the ESP from the ATX standby rail (24-pin, purple wire), e.g. through a
  USB header adapter that takes 5VSB.
- **External supply**: a USB charger on the ESP's 5 V pin, with only D+/D-/GND going to the
  PC. Never join the PC's VBUS and an external 5 V.

## Wiring

Three PC817 optocouplers isolate the ESP from the front-panel header. The two switch
outputs go **in parallel** with the case buttons (2-pin Y splitters), so the case buttons
keep working. The power-LED sense goes **in series** with the case's power LED.

```text
PC817 pins: 1 = LED anode, 2 = LED cathode, 3 = emitter, 4 = collector.

PWR_SW: the ESP lights PC817 #1, its transistor shorts the power-switch pins

  ESP32-S3                    PC817 #1              front-panel header
                            +-----------+
  GPIO4 --+--[330R]-------->|1 A     C 4|---------> PWR_SW + (signal) --+
          |                 |           |                               | case power
        [100k]           +--|2 K     E 3|---------> PWR_SW - (ground) --+ button (Y splitter)
          |              |  +-----------+
  GND ----+--------------+

RESET_SW: identical, GPIO5 -> [330R] -> PC817 #2 -> RESET_SW + / RESET_SW -,
          100k GPIO5 -> GND, case reset button on the same Y splitter.

PLED sense: the PC lights PC817 #3, its transistor pulls GPIO6 low

  front-panel header          PC817 #3              ESP32-S3
                            +-----------+
  PLED + ------------------>|1 A     C 4|-----+---> GPIO6
                            |           |     |
  case LED + <--------------|2 K     E 3|--+  +--[10k]--> 3V3
  case LED - ---> PLED -    +-----------+  |
                                           +------> GND

  Without a case power LED: PLED + -> [1k] -> pin 1, pin 2 -> PLED -.
```

| ESP32-S3 | Part | To |
|---|---|---|
| GPIO4 | 330 R -> PC817 #1 anode (pin 1); cathode (pin 2) to ESP GND; 100 k GPIO4 -> GND | collector (pin 4) -> PWR_SW +, emitter (pin 3) -> PWR_SW - |
| GPIO5 | same with PC817 #2 | RESET_SW + / RESET_SW - |
| GPIO6 | 10 k pull-up to 3V3; PC817 #3 collector (pin 4); emitter (pin 3) to ESP GND | PC817 #3 input in series with the case power LED (PLED +/-) |
| USB (native, USB-Serial-JTAG) | | PC USB port or internal USB 2.0 header |

Notes:

- **Polarity of the header pins.** With the PC off, measure each header pair against
  chassis ground: the pin at 3.3-5 V is the `+` (signal) side and gets the collector. A
  reversed switch optocoupler does nothing (safe); a reversed PLED optocoupler never
  lights. Check with `HELLO` (below) before arming.
- **Values.** 330 R from a 3.3 V GPIO gives about 6 mA through the PC817 LED (Vf 1.2 V);
  at CTR >= 50 % the transistor sinks >= 3 mA, plenty for a front-panel input (about 1 mA
  into the board's pull-up). The PLED header is driven through the board's own resistor;
  in series with a case LED, the PC817 adds only its 1.2 V drop. Without a case LED, the
  1 k limits the current from a 5 V PLED+ to under 4 mA.
- **100 k pull-downs** keep the switch optocouplers dark while the ESP resets or boots
  (its GPIOs float until the firmware drives them low).
- **Pins** are configured in one place, `board_gpios!` and `BOARD` at the top of
  `src/main.rs`. Avoid the strapping pins (0, 3, 45, 46) and the USB pins (19, 20).
- **RESET_SW** is wired so the case's reset button keeps working through the same
  splitter and for a future reset command; the current protocol never presses it, and the
  firmware drives it low (off).

## Bill of materials

| Qty | Part |
|---|---|
| 1 | ESP32-S3 board with the native USB port broken out (ESP32-S3-DevKitC-1: use the port labelled `USB`, not `UART`; or an ESP32-S3 "SuperMini"/"Zero") |
| 3 | PC817 optocoupler (DIP-4) |
| 2 | 330 R resistor |
| 1 | 10 k resistor |
| 2 | 100 k resistor |
| 1 | 1 k resistor (only without a case power LED) |
| 2 | 2-pin front-panel Y splitter (PWR_SW, RESET_SW) |
| 1 | 2-pin jumper pair for PLED (series with the case LED) |
| 1 | USB cable to a powered port, or a 9-pin USB 2.0 header to USB adapter |
| - | Perfboard, Dupont wires |

## Build and flash

The firmware is a standalone cargo project (not part of the host workspace). It needs
the Xtensa Rust toolchain:

```sh
cargo install espup --locked     # or the prebuilt binary from the espup releases
espup install --targets esp32s3
. ~/export-esp.sh                # every new shell
cargo install espflash --locked

cd firmware/esp32-supervisor
cargo build --release            # -> target/xtensa-esp32s3-none-elf/release/esp32-supervisor
espflash flash --chip esp32s3 target/xtensa-esp32s3-none-elf/release/esp32-supervisor
```

`cargo run --release` builds, flashes and opens the monitor. A board that does not show
up as `303a:1001` (blank or crashed firmware) enters the ROM downloader when you hold
BOOT while plugging it in.

The last action (`LAST`) is kept in RTC memory (survives ESP resets and its watchdog) and
appended to the first sector of the `nvs` data partition (survives power loss). The
default partition table that espflash writes has that partition; with a custom table,
keep a data partition of subtype `nvs`, or `LAST` lives in RTC memory only.

## Bench check

On Linux the board appears as `/dev/ttyACM*` (by-id:
`usb-Espressif_USB_JTAG_serial_debug_unit_<mac>-if00`). Opening the port should not reset
the ESP (Linux raises DTR and RTS together, which the chip's auto-reset logic ignores); if
it ever does, the host's heartbeat gets `ERR not-armed` and re-arms. Lines end in `\n`:

```sh
picocom --omap crlf --echo /dev/ttyACM0
HELLO bench          -> HELLO 0.1.0 on      (PC running: must say "on", else fix PLED)
LAST                 -> LAST none
HB 1                 -> ERR not-armed       (supervision starts only with ARM)
```

`CYCLE` power-cycles the PC at once: try it with the ESP on standby power, PC idle.

## Protocol additions to DESIGN.md §7

All backward compatible; parsing and the state machine are in
`crates/zc-supervisor-proto`, shared with the host client and its tests.

- `HELLO <host-version> [<unix-seconds>]`: with the wall clock, `LAST` stamps are Unix
  time (`unix:<s>`), else device uptime (`uptime:<s>`).
- `LAST <stamp> <cause> <outcome>`; cause: `heartbeat-timeout`, `boot-timeout`,
  `host-request`, `gave-up`; outcome: `in-progress`, `power-on-confirmed`,
  `power-on-unconfirmed`, `power-off-failed`, `powered-off`.
- `ERR <code>` for lines the device cannot execute: `unknown`, `malformed`, `too-long`,
  `range` (ARM 0 or above 7 days), `busy` (CYCLE during a cycle), `not-armed` (HB while
  disarmed, e.g. after an ESP reset: the host re-arms).
- `HELLO`, `HB` and `ARM` all count as signs of life: they end a boot grace or a give-up.
  A running cycle always completes; `DISARM` during it takes effect afterwards.
