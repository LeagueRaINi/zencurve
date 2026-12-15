//! End to end: the client against a simulated supervisor on a pseudo-terminal. The
//! simulated device runs the same `zc_supervisor_proto::Device` state machine as the
//! firmware, on a test-driven clock, with a simulated PC behind its power switch.

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use zc_supervisor::{
    Cause, Discovery, ErrorCode, Heartbeat, HeartbeatConfig, LastAction, Outcome, Power, Stamp,
    Supervisor, SupervisorError,
};
use zc_supervisor_proto::{
    Device, DeviceConfig, FmtBuf, LineBuf, LineEvent, MAX_LINE, Request, Response, State,
};

const FW: &str = "sim-1.0";

fn pty() -> (OwnedFd, PathBuf) {
    let master =
        openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).expect("openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("ptsname");
    let path = PathBuf::from(name.to_str().expect("utf-8 pts name"));
    (master, path)
}

/// The PC behind the front-panel header: a press powers it on, a 4 s hold forces it off.
#[derive(Debug)]
struct Pc {
    on: bool,
    pressed_since: Option<u64>,
    forced_off: bool,
    presses: u32,
}

impl Pc {
    fn apply(&mut self, now: u64, pressed: bool) {
        match (self.pressed_since, pressed) {
            (None, true) => {
                self.pressed_since = Some(now);
                self.forced_off = false;
                self.presses += 1;
                self.on = true;
            }
            (Some(since), true) if now - since >= 4_000 && !self.forced_off => {
                self.on = false;
                self.forced_off = true;
            }
            (Some(_), false) => self.pressed_since = None,
            (Some(_), true) | (None, false) => {}
        }
    }
}

struct SimState {
    dev: Device,
    pc: Pc,
    /// Written to the host just before the next reply.
    noise_before_reply: Option<Vec<u8>>,
}

struct Sim {
    path: PathBuf,
    clock: Arc<AtomicU64>,
    ticked: Arc<AtomicU64>,
    state: Arc<Mutex<SimState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Sim {
    fn spawn() -> Sim {
        let (master, path) = pty();
        // Holding the slave open keeps the pty alive (and its termios) between client opens.
        let keepalive = rustix::fs::open(
            &path,
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open slave");
        rustix::io::ioctl_fionbio(&master, true).expect("nonblocking master");
        let state = Arc::new(Mutex::new(SimState {
            dev: Device::new(DeviceConfig::new(FW), None),
            pc: Pc {
                on: true,
                pressed_since: None,
                forced_off: false,
                presses: 0,
            },
            noise_before_reply: None,
        }));
        let clock = Arc::new(AtomicU64::new(0));
        let ticked = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (state, clock, ticked, stop) =
                (state.clone(), clock.clone(), ticked.clone(), stop.clone());
            std::thread::spawn(move || {
                let _keepalive = keepalive;
                device_loop(&master, &state, &clock, &ticked, &stop);
            })
        };
        Sim {
            path,
            clock,
            ticked,
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SimState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> State {
        self.lock().dev.state()
    }

    /// Advances the device clock; the device loop ticks through it in 10 ms steps.
    fn advance(&self, ms: u64) {
        let target = self.clock.fetch_add(ms, Ordering::SeqCst) + ms;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.ticked.load(Ordering::SeqCst) < target {
            assert!(Instant::now() < deadline, "device loop stalled");
            std::thread::yield_now();
        }
    }

    /// ESP reset: state machine starts over, LAST comes back from persistent memory.
    fn reset_device(&self) {
        let mut s = self.lock();
        let last = s.dev.last().map(|l| l.to_words());
        s.dev = Device::new(
            DeviceConfig::new(FW),
            last.and_then(|w| LastAction::from_words(&w)),
        );
    }

    /// USB cable pulled: the tty goes away.
    fn unplug(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.join().expect("device thread");
        }
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn device_loop(
    master: &OwnedFd,
    state: &Mutex<SimState>,
    clock: &AtomicU64,
    ticked: &AtomicU64,
    stop: &AtomicBool,
) {
    let mut lines = LineBuf::<MAX_LINE>::new();
    let idle = Timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000,
    };
    let mut now = 0;
    while !stop.load(Ordering::SeqCst) {
        let mut fds = [PollFd::new(master, PollFlags::IN)];
        let _ = rustix::event::poll(&mut fds, Some(&idle));
        let mut buf = [0u8; 256];
        let n = rustix::io::read(master, &mut buf).unwrap_or(0);
        let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
        for &byte in &buf[..n] {
            let led = s.pc.on;
            let reply = match lines.push(byte) {
                None => continue,
                Some(LineEvent::Line(line)) => match Request::parse(line) {
                    Ok(req) => s.dev.handle(&req, now, led),
                    Err(code) => Response::Err(code),
                },
                Some(LineEvent::TooLong) => Response::Err(zc_supervisor_proto::ErrorCode::TooLong),
            };
            if let Some(noise) = s.noise_before_reply.take() {
                write_all(master, &noise);
            }
            let text = FmtBuf::<{ MAX_LINE + 1 }>::line(&reply).expect("reply fits");
            write_all(master, text.as_bytes());
        }
        let target = clock.load(Ordering::SeqCst);
        loop {
            let led = s.pc.on;
            s.dev.tick(now, led);
            let pressed = s.dev.outputs().power_switch;
            s.pc.apply(now, pressed);
            if now >= target {
                break;
            }
            now = (now + 10).min(target);
        }
        drop(s);
        ticked.store(now, Ordering::SeqCst);
    }
}

fn write_all(fd: &OwnedFd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::AGAIN) => std::thread::yield_now(),
            Err(e) => panic!("pty write: {e}"),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs()
}

fn fast_beats() -> HeartbeatConfig {
    HeartbeatConfig {
        interval: Duration::from_millis(10),
        timeout: Duration::from_secs(10),
        boot_grace: Duration::from_secs(60),
    }
}

fn no_discovery(dir: &Path) -> Discovery {
    Discovery {
        by_id_dir: dir.join("by-id"),
        dev_dir: dir.join("dev"),
        sys_class_tty: dir.join("sys"),
        probe_timeout: Duration::from_millis(200),
    }
}

/// A sysfs tree under `dir` in which `sim`'s pty is an Espressif USB device: every open
/// checks the vendor id there.
fn espressif(dir: &Path, sim: &Sim) -> Discovery {
    let name = sim
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("pts name");
    fake_usb(dir, name, "7-2", "303a", "1001");
    no_discovery(dir)
}

#[test]
fn full_protocol_session() {
    let sim = Sim::spawn();
    let dir = tempfile::tempdir().expect("tempdir");
    let disc = espressif(dir.path(), &sim);
    let mut sup = Supervisor::open_with(&sim.path, &disc).expect("open");
    assert_eq!(sup.info().fw_version, FW);
    assert_eq!(sup.info().power, Power::On);
    assert_eq!(sup.last().expect("LAST"), None);

    sup.arm(Duration::from_secs(60), Duration::from_secs(300))
        .expect("ARM");
    for seq in 1..=10 {
        sim.advance(10_000);
        sup.heartbeat(seq).expect("HB");
    }
    assert_eq!(sim.state(), State::Armed);
    assert_eq!(sim.lock().pc.presses, 0, "fed: the PC is left alone");

    sup.disarm().expect("DISARM");
    assert_eq!(sim.state(), State::Disarmed);
    match sup.heartbeat(11) {
        Err(SupervisorError::Rejected {
            code: ErrorCode::NotArmed,
            ..
        }) => {}
        other => panic!("HB on a disarmed device: {other:?}"),
    }

    sup.cycle().expect("CYCLE");
    match sup.cycle() {
        Err(SupervisorError::Rejected {
            code: ErrorCode::Busy,
            ..
        }) => {}
        other => panic!("overlapping CYCLE: {other:?}"),
    }
    sim.advance(12_000);
    let last = sup.last().expect("LAST").expect("a cycle happened");
    assert_eq!(
        (last.cause, last.outcome),
        (Cause::HostRequest, Outcome::PowerOnConfirmed)
    );

    assert!(matches!(
        sup.arm(Duration::ZERO, Duration::from_secs(1)),
        Err(SupervisorError::InvalidArgument(_))
    ));
}

#[test]
fn lost_heartbeat_cold_cycles_and_the_rebooted_host_finds_out() {
    let sim = Sim::spawn();
    let dir = tempfile::tempdir().expect("tempdir");
    let disc = espressif(dir.path(), &sim);
    let t0 = unix_now();
    let mut sup = Supervisor::open_with(&sim.path, &disc).expect("open");
    sup.arm(Duration::from_secs(10), Duration::from_secs(60))
        .expect("ARM");
    drop(sup); // the host hangs

    sim.advance(10_000 + 12_000);
    {
        let s = sim.lock();
        assert_eq!(s.pc.presses, 2, "6 s hold, then the power-on press");
        assert!(s.pc.on);
        assert_eq!(s.dev.state(), State::BootGrace);
    }

    // The host comes back up: HELLO ends the grace, LAST explains the reboot.
    let mut sup = Supervisor::open_with(&sim.path, &disc).expect("reopen");
    assert_eq!(sim.state(), State::Armed);
    let last = sup.last().expect("LAST").expect("cycle recorded");
    assert_eq!(
        (last.cause, last.outcome),
        (Cause::HeartbeatTimeout, Outcome::PowerOnConfirmed)
    );
    match last.at {
        Stamp::Unix(s) => assert!(s == t0 + 10 || s == t0 + 11, "stamp {s}, HELLO at {t0}"),
        Stamp::Uptime(_) => panic!("HELLO carried the wall clock: {last:?}"),
    }
}

#[test]
fn stale_replies_and_boot_noise_are_skipped() {
    let sim = Sim::spawn();
    let dir = tempfile::tempdir().expect("tempdir");
    let disc = espressif(dir.path(), &sim);
    let mut sup = Supervisor::open_with(&sim.path, &disc).expect("open");
    sup.arm(Duration::from_secs(60), Duration::from_secs(60))
        .expect("ARM");
    sim.lock().noise_before_reply =
        Some(b"ESP-ROM:esp32s3-20210327\r\nOK 41\nLAST none\n".to_vec());
    sup.heartbeat(42)
        .expect("HB 42 despite noise and a stale OK 41");
}

#[test]
fn heartbeat_rearms_a_device_that_reset() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sim = Sim::spawn();
    let disc = espressif(dir.path(), &sim);
    let sup = Supervisor::open_with(&sim.path, &disc).expect("open");
    let mut hb = Heartbeat::arm(sup, disc.clone(), fast_beats()).expect("arm");
    assert_eq!(sim.state(), State::Armed);
    hb.beat().expect("beat");

    sim.reset_device();
    assert_eq!(sim.state(), State::Disarmed);
    hb.beat().expect("beat re-arms");
    assert_eq!(sim.state(), State::Armed);
    assert_eq!((hb.status().beats_ok, hb.status().seq), (2, 2));

    hb.disarm().expect("disarm");
    assert_eq!(sim.state(), State::Disarmed);
}

#[test]
fn heartbeat_survives_unplug_and_replug() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("dev")).expect("mkdir");
    let link = dir.path().join("dev/ttyACM0");
    let sim = Sim::spawn();
    std::os::unix::fs::symlink(&sim.path, &link).expect("symlink");

    fake_usb(dir.path(), "ttyACM0", "7-2", "303a", "1001");
    let disc = no_discovery(dir.path());
    let sup = Supervisor::open_with(&link, &disc).expect("open");
    let mut hb = Heartbeat::arm(sup, disc, fast_beats()).expect("arm");
    hb.beat().expect("beat");

    sim.unplug();
    assert!(hb.beat().expect_err("unplugged").is_link_failure());
    assert!(!hb.status().connected);
    assert!(hb.status().last_error.is_some());

    // Re-enumerated as a new tty behind the same name.
    let sim = Sim::spawn();
    std::fs::remove_file(&link).expect("rm link");
    std::os::unix::fs::symlink(&sim.path, &link).expect("symlink");
    hb.beat().expect("reconnects, re-arms and beats");
    assert_eq!(sim.state(), State::Armed);
    assert!(hb.status().connected);
    assert_eq!(hb.status().last_error, None);
}

/// Fake `/sys/class/tty/<tty>/device` -> `<usb device>/<interface>` with the IDs.
fn fake_usb(root: &Path, tty: &str, usb: &str, vid: &str, pid: &str) {
    let device = root.join("usb").join(usb);
    let interface = device.join(format!("{usb}:1.0"));
    std::fs::create_dir_all(&interface).expect("mkdir");
    std::fs::write(device.join("idVendor"), format!("{vid}\n")).expect("write");
    std::fs::write(device.join("idProduct"), format!("{pid}\n")).expect("write");
    std::fs::create_dir_all(root.join("sys").join(tty)).expect("mkdir");
    std::os::unix::fs::symlink(&interface, root.join("sys").join(tty).join("device"))
        .expect("symlink");
}

#[test]
fn discovery_finds_the_supervisor_with_and_without_udev_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let disc = no_discovery(root);
    assert!(
        Supervisor::connect_with(&disc)
            .expect("discovery")
            .is_none(),
        "nothing attached"
    );

    std::fs::create_dir_all(root.join("dev")).expect("mkdir");
    std::fs::create_dir_all(root.join("by-id")).expect("mkdir");
    // ttyACM0: a MicroPython board (seen on the target machine) that parses what it gets.
    let (pico, pico_tty) = pty();
    std::os::unix::fs::symlink(&pico_tty, root.join("dev/ttyACM0")).expect("symlink");
    fake_usb(root, "ttyACM0", "7-1", "2e8a", "0005");
    // ttyACM1: the supervisor, with udev's relative by-id link.
    let sim = Sim::spawn();
    std::os::unix::fs::symlink(&sim.path, root.join("dev/ttyACM1")).expect("symlink");
    std::os::unix::fs::symlink(
        "../dev/ttyACM1",
        root.join("by-id/usb-Espressif_USB_JTAG_serial_debug_unit_DC:DA:0C:00:00:01-if00"),
    )
    .expect("symlink");
    fake_usb(root, "ttyACM1", "7-2", "303a", "1001");
    std::fs::write(root.join("dev/ttyS0"), b"").expect("not an ACM tty: never probed");

    assert_eq!(
        disc.candidates().expect("candidates"),
        [root.join("dev/ttyACM1")]
    );
    let sup = Supervisor::connect_with(&disc)
        .expect("discovery")
        .expect("found");
    assert_eq!(sup.path(), root.join("dev/ttyACM1"));
    drop(sup);

    // No udev metadata: nothing is known to be Espressif, so nothing is probed.
    std::fs::remove_dir_all(root.join("by-id")).expect("rm by-id");
    std::fs::remove_dir_all(root.join("sys")).expect("rm sys");
    assert!(
        Supervisor::connect_with(&disc)
            .expect("discovery")
            .is_none()
    );
    let mut fds = [PollFd::new(&pico, PollFlags::IN)];
    let _ = rustix::event::poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    );
    assert!(
        !fds[0].revents().contains(PollFlags::IN),
        "the non-Espressif ttyACM was written to"
    );
}

/// The owner's MicroPython board (vendor 2e8a) parses every line it receives. When it
/// takes the `ttyACM` name the supervisor had, neither a reopen of the remembered path nor
/// the heartbeat's reconnect may write a single byte to it.
#[test]
fn a_remembered_port_taken_by_another_device_gets_no_byte() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir(root.join("dev")).expect("mkdir");
    let link = root.join("dev/ttyACM0");
    let disc = no_discovery(root);
    let sim = Sim::spawn();
    std::os::unix::fs::symlink(&sim.path, &link).expect("symlink");
    fake_usb(root, "ttyACM0", "7-2", "303a", "1001");

    let sup = Supervisor::open_with(&link, &disc).expect("open");
    let mut hb = Heartbeat::arm(sup, disc.clone(), fast_beats()).expect("arm");
    hb.beat().expect("beat");

    // Unplugged; the name goes to the other board.
    sim.unplug();
    let (pico, pico_tty) = pty();
    std::fs::remove_file(&link).expect("rm link");
    std::os::unix::fs::symlink(&pico_tty, &link).expect("symlink");
    std::fs::remove_dir_all(root.join("sys/ttyACM0")).expect("rm sysfs");
    fake_usb(root, "ttyACM0", "7-1", "2e8a", "0005");

    match Supervisor::open_with(&link, &disc) {
        Err(SupervisorError::NotEspressif {
            vendor: Some(0x2e8a),
            ..
        }) => {}
        other => panic!("reopen of a foreign port: {other:?}"),
    }
    for _ in 0..3 {
        assert!(hb.beat().expect_err("no supervisor").is_link_failure());
    }
    assert!(!hb.status().connected);
    // A port without USB metadata (and the system's sysfs knows no pty) is refused too.
    std::fs::remove_dir_all(root.join("sys/ttyACM0")).expect("rm sysfs");
    assert!(matches!(
        Supervisor::open_with(&link, &disc),
        Err(SupervisorError::NotEspressif { vendor: None, .. })
    ));
    assert!(matches!(
        Supervisor::open(&pico_tty),
        Err(SupervisorError::NotEspressif { .. })
    ));

    let mut fds = [PollFd::new(&pico, PollFlags::IN)];
    let _ = rustix::event::poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }),
    );
    assert!(
        !fds[0].revents().contains(PollFlags::IN),
        "the non-Espressif port was written to"
    );
}
