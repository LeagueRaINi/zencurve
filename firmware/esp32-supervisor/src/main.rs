//! zencurve ESP32-S3 supervisor (DESIGN.md §7).
//!
//! Speaks the line protocol over the chip's USB-Serial-JTAG port and drives the PC's
//! front-panel header through optocouplers. All protocol and supervision logic lives in
//! `zc-supervisor-proto` (shared with the host and its tests); this file is only I/O:
//! USB bytes in/out, the power-switch output, the debounced power-LED input, persistence
//! of the last action, and the chip watchdog.

#![no_std]
#![no_main]

use esp_bootloader_esp_idf::partitions::{
    self, DataPartitionSubType, PARTITION_TABLE_MAX_LEN, PartitionType,
};
use esp_hal::Blocking;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::main;
use esp_hal::ram;
use esp_hal::rtc_cntl::{Rtc, RwdtStage};
use esp_hal::time::{Duration, Instant};
use esp_hal::usb::usb_serial_jtag::{UsbSerialJtag, UsbSerialJtagTx};
use esp_storage::FlashStorage;
use portable_atomic::{AtomicU32, Ordering};
use zc_supervisor_proto::{
    Device, DeviceConfig, ErrorCode, FmtBuf, LastAction, LineBuf, LineEvent, MAX_LINE, Request,
    Response,
};

esp_bootloader_esp_idf::esp_app_desc!();

// ---------------------------------------------------------------------------------------
// Board configuration: the only place to edit for different wiring (see README.md).
// ---------------------------------------------------------------------------------------

/// GPIOs as `(PWR_SW opto, RESET_SW opto, PLED sense opto)`. Avoid the strapping pins
/// (0, 3, 45, 46) and the USB pins (19, 20).
macro_rules! board_gpios {
    ($p:ident) => {
        ($p.GPIO4, $p.GPIO5, $p.GPIO6)
    };
}

struct Board {
    /// The PLED optocoupler pulls its GPIO low while the PC's power LED is lit.
    power_led_active_low: bool,
    /// The LED level must be stable this long before it counts.
    led_debounce_ms: u64,
    /// Chip watchdog (RWDT): resets the ESP if the main loop stalls.
    watchdog_s: u64,
}

const BOARD: Board = Board {
    power_led_active_low: true,
    led_debounce_ms: 30,
    watchdog_s: 5,
};

// ---------------------------------------------------------------------------------------
// Persistence of LAST: RTC fast memory (survives resets and watchdog) and an append-only
// log in the first sector of the `nvs` data partition (survives power loss, e.g. an ESP
// powered from a USB port that the forced power-off switched off).
// ---------------------------------------------------------------------------------------

#[ram(unstable(rtc_fast, persistent))]
static RTC_LAST: [AtomicU32; LastAction::WORDS] = [const { AtomicU32::new(0) }; LastAction::WORDS];

fn rtc_load() -> Option<LastAction> {
    let words = core::array::from_fn(|i| RTC_LAST[i].load(Ordering::SeqCst));
    LastAction::from_words(&words)
}

fn rtc_store(last: &LastAction) {
    for (slot, word) in RTC_LAST.iter().zip(last.to_words()) {
        slot.store(word, Ordering::SeqCst);
    }
}

const SLOT_BYTES: usize = LastAction::WORDS * 4;
const SLOTS: u32 = FlashStorage::SECTOR_SIZE / SLOT_BYTES as u32;

/// Records appended to slots of one flash sector; the last valid slot wins. Blank slots
/// read as all-ones; a torn slot fails its checksum and is skipped.
struct FlashLog {
    flash: FlashStorage<'static>,
    base: u32,
    next_slot: u32,
}

impl FlashLog {
    /// Finds the sector and the newest record. `None` log: no `nvs` partition (or the
    /// partition table is unreadable); LAST then lives in RTC memory only.
    fn open(flash: esp_hal::peripherals::FLASH<'static>) -> (Option<Self>, Option<LastAction>) {
        let mut flash = FlashStorage::new(flash);
        let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
        let nvs = partitions::read_partition_table(&mut flash, &mut table)
            .ok()
            .and_then(|t| {
                t.find_partition(PartitionType::Data(DataPartitionSubType::Nvs))
                    .ok()
            })
            .flatten();
        let Some(nvs) = nvs else {
            return (None, None);
        };
        let mut log = FlashLog {
            flash,
            base: nvs.offset(),
            next_slot: SLOTS,
        };
        let mut newest = None;
        for slot in 0..SLOTS {
            let mut bytes = [0u8; SLOT_BYTES];
            if log.flash.read_nor(log.slot_addr(slot), &mut bytes).is_err() {
                return (None, newest);
            }
            if bytes.iter().all(|&b| b == 0xff) {
                log.next_slot = slot;
                break;
            }
            let (chunks, _) = bytes.as_chunks::<4>();
            let words = core::array::from_fn(|i| u32::from_le_bytes(chunks[i]));
            if let Some(last) = LastAction::from_words(&words) {
                newest = Some(last);
            }
        }
        (Some(log), newest)
    }

    fn slot_addr(&self, slot: u32) -> u32 {
        self.base + slot * SLOT_BYTES as u32
    }

    fn append(&mut self, last: &LastAction) {
        if self.next_slot >= SLOTS {
            if self
                .flash
                .erase(self.base, self.base + FlashStorage::SECTOR_SIZE)
                .is_err()
            {
                return;
            }
            self.next_slot = 0;
        }
        let mut bytes = [0u8; SLOT_BYTES];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(last.to_words()) {
            *chunk = word.to_le_bytes();
        }
        // A failed write leaves a torn (skipped) slot; the RTC copy still holds the record.
        let _ = self.flash.write_nor(self.slot_addr(self.next_slot), &bytes);
        self.next_slot += 1;
    }
}

// ---------------------------------------------------------------------------------------
// I/O helpers
// ---------------------------------------------------------------------------------------

/// Replies waiting for the host. Never blocks: with no host reading (PC off, port closed),
/// the USB FIFO fills and replies queue here; when even this fills, the stale replies are
/// dropped. The host discards unsolicited lines.
struct TxQueue {
    buf: [u8; 4 * (MAX_LINE + 1)],
    sent: usize,
    len: usize,
    unflushed: bool,
}

impl TxQueue {
    const fn new() -> Self {
        Self {
            buf: [0; 4 * (MAX_LINE + 1)],
            sent: 0,
            len: 0,
            unflushed: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.sent > 0 {
            self.buf.copy_within(self.sent..self.len, 0);
            self.len -= self.sent;
            self.sent = 0;
        }
        if self.buf.len() - self.len < bytes.len() {
            self.len = 0;
        }
        if let Some(dst) = self.buf.get_mut(self.len..self.len + bytes.len()) {
            dst.copy_from_slice(bytes);
            self.len += bytes.len();
        }
    }

    fn pump(&mut self, tx: &mut UsbSerialJtagTx<'_, Blocking>) {
        while self.sent < self.len {
            if tx.write_byte_nb(self.buf[self.sent]).is_err() {
                break;
            }
            self.sent += 1;
            self.unflushed = true;
        }
        if self.unflushed && tx.flush_tx_nb().is_ok() {
            self.unflushed = false;
        }
    }
}

struct Debounce {
    stable: bool,
    candidate: bool,
    since_ms: u64,
}

impl Debounce {
    fn update(&mut self, now_ms: u64, raw: bool) -> bool {
        if raw != self.candidate {
            self.candidate = raw;
            self.since_ms = now_ms;
        } else if self.candidate != self.stable && now_ms - self.since_ms >= BOARD.led_debounce_ms {
            self.stable = self.candidate;
        }
        self.stable
    }
}

fn now_ms() -> u64 {
    Instant::now().duration_since_epoch().as_millis()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // The PC's power switch must not stay "pressed": a reset releases every GPIO.
    esp_hal::system::software_reset()
}

#[main]
fn main() -> ! {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::_80MHz));

    let (power_sw_gpio, reset_sw_gpio, power_led_gpio) = board_gpios!(p);
    let mut power_sw = Output::new(power_sw_gpio, Level::Low, OutputConfig::default());
    // RESET_SW is wired for the owner's reset button path; the protocol never presses it.
    // Driving it low keeps the optocoupler off instead of floating.
    let _reset_sw = Output::new(reset_sw_gpio, Level::Low, OutputConfig::default());
    let power_led = Input::new(power_led_gpio, InputConfig::default().with_pull(Pull::Up));
    let led_lit = || power_led.is_low() == BOARD.power_led_active_low;

    let mut rtc = Rtc::new(p.RTC_TIMER);
    rtc.rwdt
        .set_timeout(RwdtStage::Stage0, Duration::from_secs(BOARD.watchdog_s));
    rtc.rwdt.enable();

    let (mut flash_log, flash_last) = FlashLog::open(p.FLASH);
    let last = rtc_load().or(flash_last);

    let (mut rx, mut tx) = UsbSerialJtag::new(p.USB_DEVICE).split();
    let mut device = Device::new(DeviceConfig::new(env!("CARGO_PKG_VERSION")), last);
    let mut lines = LineBuf::<MAX_LINE>::new();
    let mut out = TxQueue::new();
    let raw = led_lit();
    let mut led = Debounce {
        stable: raw,
        candidate: raw,
        since_ms: now_ms(),
    };

    loop {
        let now = now_ms();
        let led_on = led.update(now, led_lit());

        while let Ok(byte) = rx.read_byte() {
            let reply = match lines.push(byte) {
                None => continue,
                Some(LineEvent::Line(line)) => match Request::parse(line) {
                    Ok(request) => device.handle(&request, now, led_on),
                    Err(code) => Response::Err(code),
                },
                Some(LineEvent::TooLong) => Response::Err(ErrorCode::TooLong),
            };
            if let Ok(text) = FmtBuf::<{ MAX_LINE + 1 }>::line(&reply) {
                out.push(text.as_bytes());
            }
        }

        device.tick(now, led_on);
        power_sw.set_level(if device.outputs().power_switch {
            Level::High
        } else {
            Level::Low
        });

        if let Some(last) = device.take_changed_last() {
            rtc_store(&last);
            if let Some(log) = flash_log.as_mut() {
                log.append(&last);
            }
        }

        out.pump(&mut tx);
        rtc.rwdt.feed();
    }
}
