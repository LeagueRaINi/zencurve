//! SMN (System Management Network) register access.
//!
//! Production goes through the kernel's own SMN debugfs (Linux >= 6.15, kernel command
//! line `amd_smn_debugfs_enable`): `/sys/kernel/debug/x86/amd_smn/{node,address,value}`
//! (torvalds/linux arch/x86/kernel/amd_node.c, v6.15). The kernel serializes the PCI
//! index/data pair with its `smn_mutex`, so k10temp and friends never race us. The debugfs
//! node/address are global kernel state, so a node+address+value sequence is serialized
//! here with one process-wide mutex.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use zc_core::HwError;

/// One 32-bit SMN register space (node 0).
pub trait SmnAccess: Send + Sync {
    fn read(&self, addr: u32) -> Result<u32, HwError>;
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError>;
}

impl<T: SmnAccess + ?Sized> SmnAccess for &T {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
}

impl<T: SmnAccess + ?Sized> SmnAccess for std::sync::Arc<T> {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
}

impl<T: SmnAccess + ?Sized> SmnAccess for Box<T> {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        (**self).read(addr)
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        (**self).write(addr, val)
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serializes every debugfs node+address+value sequence of this process, across all
/// [`DebugfsSmn`] instances (the kernel's `debug_node`/`debug_address` are globals).
static DEBUGFS_SEQUENCE: Mutex<()> = Mutex::new(());

/// The three debugfs files. Abstracted so the serialization can be tested without a kernel.
trait Port: Send + Sync + fmt::Debug {
    fn set_node(&self, node: u16) -> io::Result<()>;
    fn set_address(&self, addr: u32) -> io::Result<()>;
    fn read_value(&self) -> io::Result<String>;
    fn write_value(&self, val: u32) -> io::Result<()>;
}

#[derive(Debug)]
struct FsPort {
    dir: PathBuf,
}

impl FsPort {
    /// One `write(2)` of fixed-width text: the kernel parses it with `kstrto*_from_user`
    /// (base 0, so the `0x` prefix is accepted). No truncate/create on the debugfs file.
    fn put(&self, file: &str, val: u32) -> io::Result<()> {
        let path = self.dir.join(file);
        let mut f = std::fs::OpenOptions::new().write(true).open(&path)?;
        f.write_all(format!("0x{val:08x}\n").as_bytes())
    }
}

impl Port for FsPort {
    fn set_node(&self, node: u16) -> io::Result<()> {
        self.put("node", u32::from(node))
    }
    fn set_address(&self, addr: u32) -> io::Result<()> {
        self.put("address", addr)
    }
    fn read_value(&self) -> io::Result<String> {
        std::fs::read_to_string(self.dir.join("value"))
    }
    fn write_value(&self, val: u32) -> io::Result<()> {
        self.put("value", val)
    }
}

/// SMN access through the kernel SMN debugfs, node 0.
#[derive(Debug)]
pub struct DebugfsSmn {
    port: Box<dyn Port>,
    node: u16,
}

/// Where the kernel puts the SMN debugfs (relative to the filesystem root).
pub const DEBUGFS_SMN_DIR: &str = "/sys/kernel/debug/x86/amd_smn";

const ENABLE_HINT: &str = "needs Linux >= 6.15 booted with `amd_smn_debugfs_enable` on the kernel \
     command line, debugfs mounted at /sys/kernel/debug, root, and Secure Boot off (kernel \
     lockdown blocks debugfs)";

impl DebugfsSmn {
    /// Opens `<root>/sys/kernel/debug/x86/amd_smn`. Absent or inaccessible: `Unsupported`
    /// naming what to enable.
    pub fn open(root: &Path) -> Result<Self, HwError> {
        Self::open_dir(crate::fsutil::under(root, DEBUGFS_SMN_DIR))
    }

    pub fn open_dir(dir: PathBuf) -> Result<Self, HwError> {
        for file in ["node", "address", "value"] {
            let path = dir.join(file);
            match std::fs::metadata(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(HwError::Unsupported(format!(
                        "SMN debugfs {} is not accessible ({e}): {ENABLE_HINT}",
                        path.display()
                    )));
                }
                Err(_) => {
                    return Err(HwError::Unsupported(format!(
                        "SMN debugfs {} not found: {ENABLE_HINT}",
                        path.display()
                    )));
                }
            }
        }
        Ok(Self {
            port: Box::new(FsPort { dir }),
            node: 0,
        })
    }

    fn select(&self, addr: u32) -> Result<(), HwError> {
        self.port
            .set_node(self.node)
            .map_err(|e| ctx(e, format!("SMN select node {}", self.node)))?;
        self.port
            .set_address(addr)
            .map_err(|e| ctx(e, format!("SMN select address {addr:#010x}")))
    }
}

fn ctx(e: io::Error, what: String) -> HwError {
    HwError::Io(io::Error::new(e.kind(), format!("{what}: {e}")))
}

/// Parses the kernel's `seq_printf("0x%08x\n")` output.
fn parse_hex_u32(text: &str) -> Option<u32> {
    let t = text.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u32::from_str_radix(digits, 16).ok()
}

impl SmnAccess for DebugfsSmn {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        let _seq = lock(&DEBUGFS_SEQUENCE);
        self.select(addr)?;
        // The kernel returns ENODEV for a PCI error response (all ones).
        let text = self
            .port
            .read_value()
            .map_err(|e| ctx(e, format!("SMN read {addr:#010x}")))?;
        parse_hex_u32(&text).ok_or_else(|| {
            HwError::Other(format!("SMN read {addr:#010x}: unparsable value {text:?}"))
        })
    }

    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        let _seq = lock(&DEBUGFS_SEQUENCE);
        self.select(addr)?;
        self.port
            .write_value(val)
            .map_err(|e| ctx(e, format!("SMN write {addr:#010x} = {val:#010x}")))
    }
}

/// One recorded access of a [`MemSmn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmnOp {
    Read(u32),
    Write(u32, u32),
}

/// In-memory SMN space for tests: unwritten registers read as zero; reads of addresses
/// marked with [`MemSmn::fail_reads_at`] fail like a PCI error response.
#[derive(Debug, Default)]
pub struct MemSmn {
    regs: Mutex<HashMap<u32, u32>>,
    failing: Mutex<HashSet<u32>>,
    ops: Mutex<Vec<SmnOp>>,
}

impl MemSmn {
    pub fn new() -> Self {
        Self::default()
    }
    /// Sets a register without recording an access.
    pub fn poke(&self, addr: u32, val: u32) {
        lock(&self.regs).insert(addr, val);
    }
    /// Reads a register without recording an access.
    pub fn peek(&self, addr: u32) -> u32 {
        lock(&self.regs).get(&addr).copied().unwrap_or(0)
    }
    pub fn fail_reads_at(&self, addr: u32) {
        lock(&self.failing).insert(addr);
    }
    /// Every access so far, in order.
    pub fn ops(&self) -> Vec<SmnOp> {
        lock(&self.ops).clone()
    }
}

impl SmnAccess for MemSmn {
    fn read(&self, addr: u32) -> Result<u32, HwError> {
        lock(&self.ops).push(SmnOp::Read(addr));
        if lock(&self.failing).contains(&addr) {
            return Err(HwError::Io(io::Error::other(format!(
                "SMN read {addr:#010x}: no such device"
            ))));
        }
        Ok(self.peek(addr))
    }
    fn write(&self, addr: u32, val: u32) -> Result<(), HwError> {
        lock(&self.ops).push(SmnOp::Write(addr, val));
        self.poke(addr, val);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Records whether any node+address+value sequence overlapped another one.
    #[derive(Debug, Default)]
    struct Shared {
        in_flight: AtomicBool,
        overlaps: AtomicUsize,
        completed: AtomicUsize,
        regs: Mutex<HashMap<u32, u32>>,
        address: Mutex<u32>,
    }

    #[derive(Debug)]
    struct RacePort(Arc<Shared>);

    fn dawdle() {
        std::thread::sleep(std::time::Duration::from_micros(20));
    }

    impl Port for RacePort {
        fn set_node(&self, _node: u16) -> io::Result<()> {
            if self.0.in_flight.swap(true, Ordering::SeqCst) {
                self.0.overlaps.fetch_add(1, Ordering::SeqCst);
            }
            dawdle();
            Ok(())
        }
        fn set_address(&self, addr: u32) -> io::Result<()> {
            *lock(&self.0.address) = addr;
            dawdle();
            Ok(())
        }
        fn read_value(&self) -> io::Result<String> {
            dawdle();
            let addr = *lock(&self.0.address);
            let v = lock(&self.0.regs).get(&addr).copied().unwrap_or(0);
            self.0.in_flight.store(false, Ordering::SeqCst);
            self.0.completed.fetch_add(1, Ordering::SeqCst);
            Ok(format!("0x{v:08x}\n"))
        }
        fn write_value(&self, val: u32) -> io::Result<()> {
            dawdle();
            let addr = *lock(&self.0.address);
            lock(&self.0.regs).insert(addr, val);
            self.0.in_flight.store(false, Ordering::SeqCst);
            self.0.completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn sequences_are_serialized_across_instances_and_threads() {
        let shared = Arc::new(Shared::default());
        // Two independent instances: the lock must be process-wide, not per instance.
        let a = Arc::new(DebugfsSmn {
            port: Box::new(RacePort(shared.clone())),
            node: 0,
        });
        let b = Arc::new(DebugfsSmn {
            port: Box::new(RacePort(shared.clone())),
            node: 0,
        });
        let threads: Vec<_> = (0..8u32)
            .map(|t| {
                let smn = if t % 2 == 0 { a.clone() } else { b.clone() };
                std::thread::spawn(move || {
                    for i in 0..40u32 {
                        let addr = 0x1000 * (t + 1) + i * 4;
                        smn.write(addr, t << 16 | i).map_err(|e| e.to_string())?;
                        let got = smn.read(addr).map_err(|e| e.to_string())?;
                        if got != (t << 16 | i) {
                            return Err(format!("thread {t} read {got:#x} at {addr:#x}"));
                        }
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        for th in threads {
            let res = th
                .join()
                .map_err(|_| "thread panicked".to_owned())
                .and_then(|r| r);
            assert_eq!(res, Ok(()));
        }
        assert_eq!(
            shared.overlaps.load(Ordering::SeqCst),
            0,
            "sequences interleaved"
        );
        assert_eq!(shared.completed.load(Ordering::SeqCst), 8 * 40 * 2);
    }

    #[test]
    fn fs_port_speaks_the_kernel_text_format() -> Result<(), HwError> {
        let dir = tempfile::tempdir()?;
        for f in ["node", "address", "value"] {
            std::fs::write(dir.path().join(f), "0x00000000\n")?;
        }
        let smn = DebugfsSmn::open_dir(dir.path().to_path_buf())?;
        smn.write(0x03b1_0524, 0xdead_beef)?;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("address"))?,
            "0x03b10524\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("value"))?,
            "0xdeadbeef\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("node"))?,
            "0x00000000\n"
        );
        // The kernel's seq_printf output, as read back.
        std::fs::write(dir.path().join("value"), "0x00000001\n")?;
        assert_eq!(smn.read(0x03b1_0570)?, 1);
        std::fs::write(dir.path().join("value"), "garbage\n")?;
        assert!(matches!(smn.read(0x03b1_0570), Err(HwError::Other(_))));
        Ok(())
    }

    #[test]
    fn absent_debugfs_is_unsupported_with_the_cmdline_hint() -> Result<(), HwError> {
        let root = tempfile::tempdir()?;
        let err = DebugfsSmn::open(root.path()).err();
        match err {
            Some(HwError::Unsupported(msg)) => {
                assert!(msg.contains("amd_smn_debugfs_enable"), "{msg}");
                assert!(msg.contains("6.15"), "{msg}");
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn mem_smn_records_and_fails_on_request() {
        let smn = MemSmn::new();
        assert!(smn.write(4, 7).is_ok());
        assert_eq!(smn.read(4).ok(), Some(7));
        smn.fail_reads_at(8);
        assert!(smn.read(8).is_err());
        assert_eq!(
            smn.ops(),
            vec![SmnOp::Write(4, 7), SmnOp::Read(4), SmnOp::Read(8)]
        );
    }
}
